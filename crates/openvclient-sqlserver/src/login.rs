//! SSMS-style login properties: load the current state and generate the T-SQL
//! that moves a login from one state to another.

use openvclient_core::sql::{DbMapping, LoginProps, ScriptStep};
use openvclient_core::{Error, Result};

use crate::{D, MsSession, text_rows};

pub const SERVER_ROLES: [&str; 8] = ["sysadmin", "serveradmin", "securityadmin", "processadmin", "setupadmin", "bulkadmin", "diskadmin", "dbcreator"];
pub const DB_ROLES: [&str; 9] = ["db_owner", "db_accessadmin", "db_securityadmin", "db_ddladmin", "db_backupoperator", "db_datareader", "db_datawriter", "db_denydatareader", "db_denydatawriter"];

fn flag(v: &Option<String>) -> bool {
    v.as_deref().is_some_and(|s| s != "0" && !s.is_empty())
}

pub async fn load(s: &MsSession, name: Option<&str>) -> Result<LoginProps> {
    let mut c = s.conn(Some("master")).await?;
    let databases: Vec<String> =
        text_rows(&mut c, "SELECT name FROM sys.databases WHERE state = 0 AND HAS_DBACCESS(name) = 1 ORDER BY name", &[]).await?.into_iter().filter_map(|r| r[0].clone()).collect();
    let languages: Vec<String> = text_rows(&mut c, "SELECT name FROM sys.syslanguages ORDER BY name", &[]).await.map(|r| r.into_iter().filter_map(|r| r[0].clone()).collect()).unwrap_or_default();
    let mut props = LoginProps {
        check_policy: true,
        check_expiration: true,
        default_database: "master".into(),
        server_role_options: SERVER_ROLES.iter().map(|r| r.to_string()).collect(),
        db_role_options: DB_ROLES.iter().map(|r| r.to_string()).collect(),
        database_options: databases.clone(),
        language_options: languages,
        mappings: databases.iter().map(|d| DbMapping { database: d.clone(), ..Default::default() }).collect(),
        ..Default::default()
    };
    let Some(name) = name else { return Ok(props) };
    let rows = text_rows(
        &mut c,
        "SELECT p.name, p.type, CAST(p.is_disabled AS int), p.default_database_name, p.default_language_name, \
         CAST(ISNULL(l.is_policy_checked, 0) AS int), CAST(ISNULL(l.is_expiration_checked, 0) AS int), \
         CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.server_permissions sp WHERE sp.grantee_principal_id = p.principal_id AND sp.permission_name = 'CONNECT SQL' AND sp.state = 'D') THEN 1 ELSE 0 END AS int) \
         FROM sys.server_principals p LEFT JOIN sys.sql_logins l ON l.principal_id = p.principal_id \
         WHERE p.name = @P1 AND p.type IN ('S', 'U', 'G')",
        &[&name],
    )
    .await?;
    let r = rows.first().ok_or_else(|| Error::invalid(format!("Login {name} not found")))?;
    props.name = r[0].clone().unwrap_or_default();
    props.windows_auth = r[1].as_deref() != Some("S");
    props.disabled = flag(&r[2]);
    props.default_database = r[3].clone().unwrap_or_else(|| "master".into());
    props.default_language = r[4].clone().unwrap_or_default();
    props.check_policy = flag(&r[5]);
    props.check_expiration = flag(&r[6]);
    props.connect_denied = flag(&r[7]);
    props.server_roles = text_rows(
        &mut c,
        "SELECT r.name FROM sys.server_role_members m JOIN sys.server_principals r ON r.principal_id = m.role_principal_id \
         JOIN sys.server_principals p ON p.principal_id = m.member_principal_id WHERE p.name = @P1",
        &[&name],
    )
    .await?
    .into_iter()
    .filter_map(|r| r[0].clone())
    .collect();
    for m in &mut props.mappings {
        // Three-part names read any database over this one connection.
        let db = D.quote_ident(&m.database);
        let q = format!("SELECT name, default_schema_name FROM {db}.sys.database_principals WHERE sid = SUSER_SID(@P1) AND type IN ('S', 'U', 'G')");
        // A database we cannot read stays unmapped rather than failing the dialog.
        let Ok(rows) = text_rows(&mut c, &q, &[&name]).await else { continue };
        let Some(u) = rows.first() else { continue };
        let user = u[0].clone().unwrap_or_default();
        let q = format!(
            "SELECT r.name FROM {db}.sys.database_role_members rm JOIN {db}.sys.database_principals r ON r.principal_id = rm.role_principal_id \
             JOIN {db}.sys.database_principals p ON p.principal_id = rm.member_principal_id WHERE p.sid = SUSER_SID(@P1) AND p.type IN ('S', 'U', 'G')"
        );
        m.roles = text_rows(&mut c, &q, &[&name]).await.map(|r| r.into_iter().filter_map(|r| r[0].clone()).collect()).unwrap_or_default();
        m.default_schema = u[1].clone().unwrap_or_default();
        m.user = Some(user);
    }
    Ok(props)
}

fn on(b: bool) -> &'static str {
    if b { "ON" } else { "OFF" }
}

pub fn script(original: Option<&LoginProps>, new: &LoginProps, redact: bool) -> Result<Vec<ScriptStep>> {
    let name = new.name.trim();
    if name.is_empty() {
        return Err(Error::invalid("Login name is required"));
    }
    let who = D.quote_ident(name);
    let pw = |p: &str| if redact { "N'********'".to_string() } else { D.quote_literal(p) };
    let master = |sql: String| ScriptStep { database: None, sql };
    let mut steps = Vec::new();
    let sql_login = !new.windows_auth;

    match original {
        None => {
            if sql_login && new.password.is_empty() {
                return Err(Error::invalid("A password is required for a SQL Server login"));
            }
            if new.must_change && !(new.check_policy && new.check_expiration) {
                return Err(Error::invalid("\"User must change password\" needs password policy and expiration enforced"));
            }
            let mut opts = Vec::new();
            if !new.default_database.is_empty() {
                opts.push(format!("DEFAULT_DATABASE = {}", D.quote_ident(&new.default_database)));
            }
            if !new.default_language.is_empty() {
                opts.push(format!("DEFAULT_LANGUAGE = {}", D.quote_ident(&new.default_language)));
            }
            let sql = if sql_login {
                opts.push(format!("CHECK_EXPIRATION = {}", on(new.check_expiration)));
                opts.push(format!("CHECK_POLICY = {}", on(new.check_policy)));
                let mut s = format!("CREATE LOGIN {who} WITH PASSWORD = {}", pw(&new.password));
                if new.must_change {
                    s.push_str(" MUST_CHANGE");
                }
                for o in &opts {
                    s.push_str(&format!(", {o}"));
                }
                s
            } else if opts.is_empty() {
                format!("CREATE LOGIN {who} FROM WINDOWS")
            } else {
                format!("CREATE LOGIN {who} FROM WINDOWS WITH {}", opts.join(", "))
            };
            steps.push(master(format!("{sql};")));
        }
        Some(o) => {
            let mut opts = Vec::new();
            if new.default_database != o.default_database && !new.default_database.is_empty() {
                opts.push(format!("DEFAULT_DATABASE = {}", D.quote_ident(&new.default_database)));
            }
            if new.default_language != o.default_language && !new.default_language.is_empty() {
                opts.push(format!("DEFAULT_LANGUAGE = {}", D.quote_ident(&new.default_language)));
            }
            for opt in opts {
                steps.push(master(format!("ALTER LOGIN {who} WITH {opt};")));
            }
            if sql_login {
                // Expiration depends on policy: drop it first, add it last.
                if o.check_expiration && !new.check_expiration {
                    steps.push(master(format!("ALTER LOGIN {who} WITH CHECK_EXPIRATION = OFF;")));
                }
                if o.check_policy != new.check_policy {
                    steps.push(master(format!("ALTER LOGIN {who} WITH CHECK_POLICY = {};", on(new.check_policy))));
                }
                if !o.check_expiration && new.check_expiration {
                    steps.push(master(format!("ALTER LOGIN {who} WITH CHECK_EXPIRATION = ON;")));
                }
                if new.password.is_empty() {
                    if new.must_change {
                        return Err(Error::invalid("Enter a new password to require a change at next login"));
                    }
                } else {
                    if new.must_change && !(new.check_policy && new.check_expiration) {
                        return Err(Error::invalid("\"User must change password\" needs password policy and expiration enforced"));
                    }
                    steps.push(master(format!("ALTER LOGIN {who} WITH PASSWORD = {}{};", pw(&new.password), if new.must_change { " MUST_CHANGE" } else { "" })));
                }
            }
        }
    }

    let empty = LoginProps::default();
    let o = original.unwrap_or(&empty);
    for (role, add) in role_changes(&o.server_roles, &new.server_roles) {
        steps.push(master(format!("ALTER SERVER ROLE {} {} MEMBER {who};", D.quote_ident(&role), if add { "ADD" } else { "DROP" })));
    }
    if new.connect_denied != o.connect_denied && (original.is_some() || new.connect_denied) {
        steps.push(master(format!("{} CONNECT SQL TO {who};", if new.connect_denied { "DENY" } else { "GRANT" })));
    }
    if new.disabled != o.disabled && (original.is_some() || new.disabled) {
        steps.push(master(format!("ALTER LOGIN {who} {};", if new.disabled { "DISABLE" } else { "ENABLE" })));
    }

    for m in &new.mappings {
        let before = o.mappings.iter().find(|x| x.database == m.database).cloned().unwrap_or_default();
        if before == *m {
            continue;
        }
        let db = Some(m.database.clone());
        let step = |sql: String| ScriptStep { database: db.clone(), sql };
        match (&before.user, &m.user) {
            (None, Some(u)) => {
                if u.trim().is_empty() {
                    return Err(Error::invalid(format!("Enter a user name for database {}", m.database)));
                }
                let schema = if m.default_schema.is_empty() { String::new() } else { format!(" WITH DEFAULT_SCHEMA = {}", D.quote_ident(&m.default_schema)) };
                steps.push(step(format!("CREATE USER {} FOR LOGIN {who}{schema};", D.quote_ident(u))));
            }
            (Some(old), Some(u)) => {
                let mut cur = old.clone();
                if u != old {
                    steps.push(step(format!("ALTER USER {} WITH NAME = {};", D.quote_ident(old), D.quote_ident(u))));
                    cur = u.clone();
                }
                if m.default_schema != before.default_schema && !m.default_schema.is_empty() {
                    steps.push(step(format!("ALTER USER {} WITH DEFAULT_SCHEMA = {};", D.quote_ident(&cur), D.quote_ident(&m.default_schema))));
                }
            }
            (Some(old), None) => {
                steps.push(step(format!("DROP USER {};", D.quote_ident(old))));
                continue;
            }
            (None, None) => continue,
        }
        let user = D.quote_ident(m.user.as_deref().unwrap_or_default());
        for (role, add) in role_changes(&before.roles, &m.roles) {
            steps.push(step(format!("ALTER ROLE {} {} MEMBER {user};", D.quote_ident(&role), if add { "ADD" } else { "DROP" })));
        }
    }
    Ok(steps)
}

/// `(role, add)` pairs; `public` membership is implicit and never changed.
fn role_changes(before: &[String], after: &[String]) -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> = after.iter().filter(|r| *r != "public" && !before.contains(r)).map(|r| (r.clone(), true)).collect();
    v.extend(before.iter().filter(|r| *r != "public" && !after.contains(r)).map(|r| (r.clone(), false)));
    v
}

impl MsSession {
    pub(crate) async fn set_login_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        let sql = format!("ALTER LOGIN {} {}", D.quote_ident(name), if enabled { "ENABLE" } else { "DISABLE" });
        self.run_on(Some("master"), &sql).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> LoginProps {
        LoginProps { name: "app".into(), password: "S3cret'!".into(), check_policy: true, check_expiration: true, default_database: "master".into(), ..Default::default() }
    }

    fn sqls(steps: &[ScriptStep]) -> Vec<String> {
        steps.iter().map(|s| s.sql.clone()).collect()
    }

    #[test]
    fn create_sql_login_escapes_and_orders() {
        let mut p = base();
        p.must_change = true;
        p.server_roles = vec!["dbcreator".into(), "public".into()];
        p.mappings = vec![DbMapping { database: "shop".into(), user: Some("app".into()), default_schema: "dbo".into(), roles: vec!["db_datareader".into()] }];
        let s = script(None, &p, false).unwrap();
        let q = sqls(&s);
        assert_eq!(q[0], "CREATE LOGIN [app] WITH PASSWORD = N'S3cret''!' MUST_CHANGE, DEFAULT_DATABASE = [master], CHECK_EXPIRATION = ON, CHECK_POLICY = ON;");
        assert_eq!(q[1], "ALTER SERVER ROLE [dbcreator] ADD MEMBER [app];");
        assert_eq!(q[2], "CREATE USER [app] FOR LOGIN [app] WITH DEFAULT_SCHEMA = [dbo];");
        assert_eq!(s[2].database.as_deref(), Some("shop"));
        assert_eq!(q[3], "ALTER ROLE [db_datareader] ADD MEMBER [app];");
        assert_eq!(q.len(), 4);
    }

    #[test]
    fn redaction_hides_password() {
        let s = script(None, &base(), true).unwrap();
        let text = ScriptStep::render(&s);
        assert!(text.contains("N'********'"));
        assert!(!text.contains("S3cret"));
    }

    #[test]
    fn create_requires_password_for_sql_login() {
        let mut p = base();
        p.password.clear();
        assert!(script(None, &p, false).is_err());
        p.windows_auth = true;
        p.name = "CORP\\bob".into();
        assert_eq!(sqls(&script(None, &p, false).unwrap())[0], "CREATE LOGIN [CORP\\bob] FROM WINDOWS WITH DEFAULT_DATABASE = [master];");
    }

    #[test]
    fn alter_emits_only_differences() {
        let mut orig = base();
        orig.password.clear();
        orig.server_roles = vec!["sysadmin".into()];
        orig.mappings = vec![DbMapping { database: "shop".into(), user: Some("app".into()), default_schema: "dbo".into(), roles: vec!["db_owner".into()] }];
        assert!(script(Some(&orig), &orig, false).unwrap().is_empty());

        let mut new = orig.clone();
        new.server_roles = vec!["dbcreator".into()];
        new.default_database = "shop".into();
        new.check_expiration = false;
        new.disabled = true;
        new.connect_denied = true;
        new.mappings[0].roles = vec!["db_datareader".into()];
        new.mappings[0].default_schema = "app".into();
        let q = sqls(&script(Some(&orig), &new, false).unwrap());
        assert_eq!(
            q,
            vec![
                "ALTER LOGIN [app] WITH DEFAULT_DATABASE = [shop];",
                "ALTER LOGIN [app] WITH CHECK_EXPIRATION = OFF;",
                "ALTER SERVER ROLE [dbcreator] ADD MEMBER [app];",
                "ALTER SERVER ROLE [sysadmin] DROP MEMBER [app];",
                "DENY CONNECT SQL TO [app];",
                "ALTER LOGIN [app] DISABLE;",
                "ALTER USER [app] WITH DEFAULT_SCHEMA = [app];",
                "ALTER ROLE [db_datareader] ADD MEMBER [app];",
                "ALTER ROLE [db_owner] DROP MEMBER [app];",
            ]
        );
    }

    #[test]
    fn unmapping_drops_user_and_password_change() {
        let mut orig = base();
        orig.password.clear();
        orig.mappings = vec![DbMapping { database: "shop".into(), user: Some("app".into()), default_schema: "dbo".into(), roles: vec!["db_owner".into()] }];
        let mut new = orig.clone();
        new.mappings[0].user = None;
        new.password = "n3w".into();
        let q = sqls(&script(Some(&orig), &new, false).unwrap());
        assert_eq!(q, vec!["ALTER LOGIN [app] WITH PASSWORD = N'n3w';", "DROP USER [app];"]);
        new.password.clear();
        new.must_change = true;
        assert!(script(Some(&orig), &new, false).is_err());
    }
}
