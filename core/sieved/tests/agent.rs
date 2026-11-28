//! Agent mode: an agent reads untriaged and sent mail through the CLI and stores its own decisions,
//! with no model running. A bad decision file changes nothing.

use std::path::Path;
use std::process::Command;

use serde_json::Value;
use sieve_core::model::Message;
use sieve_core::store::{Account, Store, now};

fn sieve(home: &Path, args: &[&str]) -> (bool, Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_sieve")).args(args).env("SIEVE_HOME", home).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    (out.status.success(), serde_json::from_str(&stdout).unwrap_or(Value::Null), String::from_utf8_lossy(&out.stderr).to_string())
}

#[test]
fn agent_triages_and_opens_followups() {
    let home = std::env::temp_dir().join(format!("sieve-agent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let st = Store::open(&home.join("sieve.db")).unwrap();
    let a = st
        .add_account(&Account {
            id: 0,
            name: "Ana".into(),
            email: "ana@sieve.test".into(),
            imap_host: "127.0.0.1".into(),
            imap_port: 1,
            imap_security: "none".into(),
            smtp_host: "127.0.0.1".into(),
            smtp_port: 1,
            smtp_security: "none".into(),
            username: "ana@sieve.test".into(),
        })
        .unwrap();
    let t = now() - 3600;
    let mut ids = vec![];
    for (i, (from, subject, body, outgoing)) in [
        ("mihai@client.test", "Offer", "Could you send me the offer by tomorrow?", false),
        ("news@shop.test", "Sale", "Today only: 30% off. Unsubscribe here.", false),
        ("ana@sieve.test", "Contract", "Could you send the signed contract by Friday?", true),
    ]
    .into_iter()
    .enumerate()
    {
        ids.push(
            st.insert_message(&Message {
                account_id: a,
                folder: if outgoing { "Sent" } else { "INBOX" }.into(),
                uid: i as u32 + 1,
                message_id: format!("m{i}@test"),
                thread_id: format!("m{i}@test"),
                from_addr: from.into(),
                to: vec![if outgoing { "dan@client.test" } else { "ana@sieve.test" }.into()],
                subject: subject.into(),
                body: body.into(),
                lang: "en".into(),
                date: t + i as i64,
                outgoing,
                ..Default::default()
            })
            .unwrap()
            .unwrap(),
        );
    }
    drop(st);

    let (ok, v, err) = sieve(&home, &["untriaged"]);
    assert!(ok, "{err}");
    let msgs = v["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert!(v["instructions"].as_str().unwrap().len() > 100);
    assert!(msgs.iter().any(|m| m["text"].as_str().unwrap().contains("Could you send me the offer")));

    // A bad file (unknown category) stores nothing, not even the good item before it.
    let bad = home.join("bad.json");
    std::fs::write(&bad, format!(r#"[{{"id": {}, "category": "reply_today"}}, {{"id": {}, "category": "spam"}}]"#, ids[0], ids[1]))
        .unwrap();
    let (ok, _, err) = sieve(&home, &["triage", "--file", bad.to_str().unwrap()]);
    assert!(!ok && err.contains("unknown category spam"), "{err}");
    assert_eq!(sieve(&home, &["untriaged"]).1["messages"].as_array().unwrap().len(), 2);

    // Sent mail can't be triaged.
    std::fs::write(&bad, format!(r#"[{{"id": {}, "category": "informative"}}]"#, ids[2])).unwrap();
    assert!(!sieve(&home, &["triage", "--file", bad.to_str().unwrap()]).0);

    let good = home.join("triage.json");
    std::fs::write(
        &good,
        format!(
            r#"[{{"id": {}, "category": "reply_today", "reason": "client asks for the offer"}}, {{"id": {}, "category": "newsletter", "reason": "promotion"}}]"#,
            ids[0], ids[1]
        ),
    )
    .unwrap();
    let (ok, v, err) = sieve(&home, &["triage", "--file", good.to_str().unwrap()]);
    assert!(ok, "{err}");
    assert_eq!(v["stored"], 2);
    assert!(sieve(&home, &["untriaged"]).1["messages"].as_array().unwrap().is_empty());
    let (_, inbox, _) = sieve(&home, &["inbox", "--json", "--category", "reply_today"]);
    assert!(inbox.to_string().contains("Offer"), "{inbox}");

    // Follow-ups.
    let (ok, v, err) = sieve(&home, &["outgoing"]);
    assert!(ok, "{err}");
    let out = v["messages"].as_array().unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["might_ask"], true);
    assert_eq!(out[0]["answered"], false);
    let f = home.join("followup.json");
    std::fs::write(
        &f,
        format!(r#"[{{"id": {}, "expects_reply": true, "waiting_on": "dan@client.test", "what": "the signed contract"}}]"#, ids[2]),
    )
    .unwrap();
    let (ok, v, err) = sieve(&home, &["followup", "--file", f.to_str().unwrap()]);
    assert!(ok, "{err}");
    assert_eq!(v["followups_opened"], 1);
    assert!(sieve(&home, &["outgoing"]).1["messages"].as_array().unwrap().is_empty());
    let (_, fu, _) = sieve(&home, &["followups"]);
    assert!(fu.to_string().contains("the signed contract"), "{fu}");

    let _ = std::fs::remove_dir_all(&home);
}
