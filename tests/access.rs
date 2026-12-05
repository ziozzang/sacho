use axum::http::{HeaderMap, HeaderValue};
use sacho::{
    access,
    config::Config,
    db::{self, CheckSpec, Observation},
    monitoring,
};
use serde_json::Value;

#[test]
fn internal_or_groups_requires_network_or_membership_even_for_administrators() -> anyhow::Result<()>
{
    let database = db::open(":memory:")?;
    let conn = database.lock().unwrap();
    conn.execute(
        "INSERT INTO settings(key,value) VALUES('access.groups',?)",
        [r#"[{"name":"owners","emails":["owner@example.com"]}]"#],
    )?;
    let mut cfg = Config::default();
    cfg.auth.mode = "auth-proxy".into();
    cfg.auth.admins = vec!["other-admin@example.com".into()];
    cfg.auth.internal_client_cidrs = vec!["192.0.2.0/24".parse()?, "2001:db8::/64".parse()?];
    cfg.auth.internal_client_exclusions = vec!["192.0.2.1".parse()?];
    cfg.validate()?;

    let spec = CheckSpec {
        visibility: "internal_or_groups".into(),
        access_groups: vec!["owners".into()],
        ..Default::default()
    };
    access::validate(&spec)?;
    for (address, identity, allowed) in [
        (Some("192.0.2.30"), None, true),
        (Some("::ffff:192.0.2.30"), None, true),
        (Some("2001:db8::42"), None, true),
        (Some("192.0.2.1"), None, false),
        (Some("192.0.2.30, 203.0.113.1"), None, false),
        (None, None, false),
        (Some("203.0.113.1"), None, false),
        (Some("203.0.113.1"), Some("other-admin@example.com"), false),
        (Some("203.0.113.1"), Some("OWNER@example.com"), true),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.30"));
        if let Some(address) = address {
            headers.insert("x-real-ip", HeaderValue::from_static(address));
        }
        if let Some(identity) = identity {
            headers.insert("x-forwarded-email", HeaderValue::from_static(identity));
        }
        assert_eq!(
            access::Reader::new(&conn, &cfg, &headers)?.allowed(&spec),
            allowed
        );
    }
    let mut duplicate = HeaderMap::new();
    duplicate.append("x-real-ip", HeaderValue::from_static("192.0.2.30"));
    duplicate.append("x-real-ip", HeaderValue::from_static("192.0.2.31"));
    assert!(!access::Reader::new(&conn, &cfg, &duplicate)?.allowed(&spec));
    Ok(())
}
#[test]
fn queued_public_email_rechecks_current_visibility_but_operational_webhooks_remain_allowed()
-> anyhow::Result<()> {
    let database = db::open(":memory:")?;
    let mut conn = database.lock().unwrap();
    conn.execute("INSERT INTO subscribers(id,email,token,verified,created_at) VALUES('subscriber','reader@example.com','fixture-token',1,?)",[db::now()])?;
    conn.execute("INSERT INTO webhooks(id,name,url) VALUES('hook','operational fixture','http://localhost/hook')",[])?;
    let mut spec = CheckSpec {
        name: "Visibility fixture".into(),
        target: "https://example.com".into(),
        ..Default::default()
    };
    let id = db::save(&mut conn, None, &spec)?;
    let item = db::items(&conn)?.remove(0);
    db::record(
        &mut conn,
        &item,
        &Observation {
            status: "outage".into(),
            latency_ms: 1,
            output: String::new(),
            detail: String::new(),
        },
    )?;
    let (email_id, text): (i64, String) = conn.query_row(
        "SELECT id,payload FROM outbox WHERE kind='email'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let event: Value = serde_json::from_str(&text)?;
    assert!(access::public_event(&conn, &event)?);
    spec.visibility = "groups".into();
    spec.access_groups = vec!["operations".into()];
    db::save(&mut conn, Some(id), &spec)?;
    assert!(!monitoring::permit_delivery(
        &conn,
        email_id,
        "email",
        "reader@example.com",
        &event
    )?);
    assert!(monitoring::permit_delivery(
        &conn,
        999,
        "webhook",
        "http://localhost/hook",
        &event
    )?);
    let reason: String =
        conn.query_row("SELECT error FROM outbox WHERE id=?", [email_id], |r| {
            r.get(0)
        })?;
    assert_eq!(reason, "suppressed: restricted monitoring data");
    Ok(())
}
