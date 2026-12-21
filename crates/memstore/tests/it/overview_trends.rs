//! The Overview's trends, end to end against a real `ampup-memory serve --local`: a window of 7 days or fewer is
//! split into days and a longer one into weeks, the oldest point taking the days left over, and the points add up to
//! the window's total.
//!
//! The sessions are sent as the hook client sends a machine's past ones (`occurred_at`): the share of sessions served
//! a note counts each by when it was sent, as the window's total (and the Home page) does, so all of them are in the
//! newest point whatever day they ran.

use std::time::Duration;

use serde_json::{Value, json};

use crate::local_serve::{free_port, serve_local};

const DAY_MICROS: i64 = 86_400 * 1_000_000;

/// Ends session `id` as the hook client does, dated `days_ago` days back.
async fn past_session(port: u16, id: &str, days_ago: f64) {
    let at = chrono::Utc::now() - chrono::Duration::seconds((days_ago * 86_400.0) as i64);
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "end_session",
        "arguments": {"session_id": id, "harness": "codex", "task": format!("session {id}"),
                      "transcript": "User: tidy the readme\nAssistant: tidied", "outcome": "tidied",
                      "occurred_at": at.to_rfc3339()}}});
    let v: Value = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp/hook"))
        .header("x-memstore-hooks", "sessions")
        .json(&call)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(v["result"]["isError"], json!(true), "{v}");
}

/// `req` on `path`, sent as the page the local server served (Studio), which is answered as the org's admin.
async fn ask(port: u16, path: &str, req: Value) -> Value {
    let here = format!("127.0.0.1:{port}");
    let res = reqwest::Client::new()
        .post(format!("http://{here}{path}"))
        .header("host", &here)
        .header("origin", format!("http://{here}"))
        .json(&req)
        .send()
        .await
        .unwrap();
    let status = res.status();
    let v: Value = res.json().await.unwrap_or_default();
    assert!(status.is_success(), "{path} {req}: {status} {v}");
    v
}

/// A trend's points: each `(from, to)`, checked to follow on from one another up to about now.
fn spans(trend: &Value, step_days: i64, points: usize) -> Vec<(i64, i64)> {
    assert_eq!(trend["step_days"], step_days, "{trend}");
    let p = trend["points"]
        .as_array()
        .unwrap_or_else(|| panic!("{trend}"));
    assert_eq!(p.len(), points, "{trend}");
    let spans: Vec<(i64, i64)> = p
        .iter()
        .map(|p| (p["from"].as_i64().unwrap(), p["to"].as_i64().unwrap()))
        .collect();
    for w in spans.windows(2) {
        assert_eq!(w[0].1, w[1].0, "the points follow on: {trend}");
    }
    let now = chrono::Utc::now().timestamp_micros();
    assert!(
        (now - spans.last().unwrap().1).abs() < 60_000_000,
        "the last point ends now: {trend}"
    );
    // Every point but the oldest is one step long; the oldest takes what is left of the window.
    for &(from, to) in &spans[1..spans.len() - 1] {
        assert_eq!(to - from, step_days * DAY_MICROS, "{trend}");
    }
    spans
}

#[tokio::test]
async fn the_overview_splits_its_window_into_days_or_weeks_that_add_up() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    // Ended sessions are committed every second, not every minute: the report sees them at once.
    let _server = serve_local(
        dir.path(),
        port,
        &[("AMPUP_MEMORY_SESSION_FLUSH_SECS", "1")],
    )
    .await;
    // Half a day off each day's edge, so no session sits on a point's boundary.
    for (id, days_ago) in [
        ("a-past-session-1", 1.5),
        ("a-past-session-10", 10.5),
        ("a-past-session-20", 20.5),
        ("a-past-session-40", 40.5),
    ] {
        past_session(port, id, days_ago).await;
    }

    // Sessions and those served, by point, as the share of sessions served a note reads them.
    let serving = |v: &Value| -> (Vec<i64>, i64) {
        let s = &v["serving"];
        let n = s["trend"]["points"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"))
            .iter()
            .map(|p| p["sessions"].as_i64().unwrap())
            .collect();
        (n, s["sessions"].as_i64().unwrap())
    };
    let activity = |days: i64| {
        ask(
            port,
            "/admin",
            json!({"op": "activity", "since_secs": days * 86_400, "limit": 1}),
        )
    };

    // The sessions are kept in the background: wait until the 90 days count all four.
    let up = std::time::Instant::now();
    let quarter = loop {
        let v = activity(90).await;
        if v["serving"]["sessions"] == 4 {
            break v;
        }
        assert!(up.elapsed() < Duration::from_secs(60), "{v}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    };

    // Each window: its days or weeks, the oldest taking what is left (90 days: 13; 30 days: 9), and every session in
    // the newest point, where the total counts it.
    for (days, step, n, oldest) in [(90, 7, 12, 13), (30, 7, 4, 9), (7, 1, 7, 1)] {
        let v = if days == 90 {
            quarter.clone()
        } else {
            activity(days).await
        };
        let s = spans(&v["serving"]["trend"], step, n);
        // Within a second: the window's start and the points' are each read from the clock, a moment apart.
        assert!(
            ((s[0].1 - s[0].0) - oldest * DAY_MICROS).abs() < 1_000_000,
            "{days} days: {v}"
        );
        let (points, total) = serving(&v);
        assert_eq!(total, 4, "{days} days: {v}");
        assert_eq!(points.iter().sum::<i64>(), total, "{days} days: {v}");
        assert_eq!(points[n - 1], total, "{days} days: {v}");
    }

    // The comparison of served and held-out sessions splits each window the same way, each point with both groups.
    for (days, step, n) in [(7, 1, 7), (30, 7, 4), (90, 7, 12)] {
        let v = ask(port, "/browse", json!({"op": "savings", "days": days})).await;
        spans(&v["trend"], step, n);
        for p in v["trend"]["points"].as_array().unwrap() {
            assert!(p["advice"].is_object() && p["holdout"].is_object(), "{p}");
        }
    }

    // Each day of the sessions page says how many served notes were judged and applied, for the applied share's trend.
    let v = ask(
        port,
        "/browse",
        json!({"op": "agent_sessions", "whose": "all", "days": 7}),
    )
    .await;
    let days = v["by_day"].as_array().unwrap_or_else(|| panic!("{v}"));
    assert!(!days.is_empty(), "{v}");
    for d in days {
        assert!(
            d["notes_judged"].is_u64() && d["notes_applied"].is_u64(),
            "{d}"
        );
    }
}
