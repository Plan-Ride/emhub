//! The database set up at the start (hub.init_db): every table, the columns older versions added later, the saved
//! replies to start with, and the first admin of an empty database (HUB_BOOTSTRAP_USER / HUB_BOOTSTRAP_PASSWORD).

const SCHEMA: &str = include_str!("schema.sql");
const REPLIES: &str = include_str!("default_replies.json");

pub fn init() -> Result<(), String> {
    let conn = crate::admin::open()?;
    let e = |x: rusqlite::Error| x.to_string();
    conn.execute_batch(SCHEMA).map_err(e)?;
    let cols = |table: &str| -> Vec<String> {
        conn.prepare(&format!("PRAGMA table_info({table})")).and_then(|mut s| s.query_map([], |r| r.get::<_, String>(1))?.collect()).unwrap_or_default()
    };
    if !cols("community_reports").contains(&"kind".to_string()) {
        conn.execute("ALTER TABLE community_reports ADD COLUMN kind TEXT NOT NULL DEFAULT 'position'", []).map_err(e)?;
    }
    if !cols("bugs").contains(&"kind".to_string()) {
        conn.execute("ALTER TABLE bugs ADD COLUMN kind TEXT NOT NULL DEFAULT 'bug'", []).map_err(e)?;
    }
    if !cols("users").contains(&"oidc_only".to_string()) {
        conn.execute("ALTER TABLE users ADD COLUMN oidc_only INTEGER NOT NULL DEFAULT 0", []).map_err(e)?;
    }
    let bug_cols = cols("bugs");
    for col in ["lang", "labels", "fixed_in"] {
        if !bug_cols.contains(&col.to_string()) {
            conn.execute(&format!("ALTER TABLE bugs ADD COLUMN {col} TEXT NOT NULL DEFAULT ''"), []).map_err(e)?;
        }
    }
    if !cols("users").contains(&"role".to_string()) {
        // everyone so far could do everything; new accounts start with nothing
        conn.execute_batch("BEGIN; ALTER TABLE users ADD COLUMN role TEXT NOT NULL DEFAULT 'custom'; ALTER TABLE users ADD COLUMN perms TEXT NOT NULL DEFAULT '{}';
                            UPDATE users SET role='admin'; COMMIT;").map_err(e)?;
    }
    let any = |sql: &str| conn.query_row(sql, [], |_| Ok(())).is_ok();
    if !any("SELECT 1 FROM saved_replies LIMIT 1") {
        let replies: Vec<(String, String, String)> = serde_json::from_str(REPLIES).map_err(|x| x.to_string())?;
        for (title, sk, en) in replies {
            conn.execute("INSERT INTO saved_replies(title, body_sk, body_en, updated_at) VALUES (?1,?2,?3,?4)", rusqlite::params![title, sk, en, crate::community::now()]).map_err(e)?;
        }
    }
    if !any("SELECT 1 FROM users LIMIT 1") {
        let username = std::env::var("HUB_BOOTSTRAP_USER").unwrap_or_else(|_| "karafamichal".into());
        let mut password = std::env::var("HUB_BOOTSTRAP_PASSWORD").unwrap_or_default();
        if password.is_empty() {
            password = crate::shares::token(9);
            println!("[emhub-rs] created admin '{username}' with password: {password}");
        }
        conn.execute("INSERT INTO users(username, password_hash, email, created_at, role) VALUES (?1,?2,?3,?4,'admin')",
                     rusqlite::params![username, crate::admin_writes::hash_password(&password), std::env::var("HUB_ADMIN_EMAIL").unwrap_or_default(), crate::community::now()]).map_err(e)?;
    }
    Ok(())
}
