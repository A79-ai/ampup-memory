//! The alerts channel's evaluator (`memstore::alerts`), driven with readings as a server would take them
//! each evaluation, and its events against the contract the control plane reads. The flow through a real
//! enrolled server is in `control_plane_flow`.

use chrono::{DateTime, TimeDelta, Utc};
use memstore::alerts::{Evaluator, Readings};
use memstore::telemetry::{AlertEvent, AlertName, AlertState, Severity, check};
use serde_json::{Value, json};

fn t0() -> DateTime<Utc> {
    "2026-10-17T04:00:00Z".parse().unwrap()
}

/// The `i`th evaluation's time, a minute apart.
fn at(i: i64) -> DateTime<Utc> {
    t0() + TimeDelta::minutes(i)
}

fn blocked(on: bool) -> Readings {
    Readings {
        directory_blocked: on,
        ..Default::default()
    }
}

fn disk(used: f64) -> Readings {
    Readings {
        disk_used: Some(used),
        ..Default::default()
    }
}

/// Run `readings` one a minute from `t0`; every step's events.
fn run(ev: &mut Evaluator, readings: &[Readings]) -> Vec<Vec<AlertEvent>> {
    readings
        .iter()
        .enumerate()
        .map(|(i, r)| ev.step(at(i as i64), r))
        .collect()
}

#[test]
fn an_alert_fires_only_after_its_condition_holds_twice_in_a_row() {
    let mut ev = Evaluator::new();
    // A blip: held once, then clear. Nothing is sent, and the next hold starts over.
    let steps = run(
        &mut ev,
        &[blocked(true), blocked(false), blocked(true), blocked(true)],
    );
    assert!(steps[0].is_empty() && steps[1].is_empty() && steps[2].is_empty());
    assert_eq!(
        steps[3],
        vec![AlertEvent {
            name: AlertName::DirectoryBlocked,
            severity: Severity::Critical,
            state: AlertState::Firing,
            started_at: at(2),
            ended_at: None,
            count: 2,
        }],
        "fired on the second evaluation in a row, started at the first"
    );
    assert_eq!(
        ev.firing(),
        vec![(AlertName::DirectoryBlocked, Severity::Critical)]
    );
}

#[test]
fn an_alert_resolves_only_after_two_clear_evaluations_and_says_when_it_ended() {
    let mut ev = Evaluator::new();
    let steps = run(
        &mut ev,
        &[
            blocked(true),
            blocked(true),  // fires, count 2
            blocked(false), // clear once: still firing
            blocked(true),  // held again: count 3
            blocked(false), // clear once
            blocked(false), // clear twice: resolved, ended at the first of the two
        ],
    );
    assert_eq!(steps[1].len(), 1);
    assert!(steps[2].is_empty() && steps[3].is_empty() && steps[4].is_empty());
    assert_eq!(ev.firing(), vec![], "resolved");
    let resolved = &steps[5];
    assert_eq!(
        resolved,
        &vec![AlertEvent {
            name: AlertName::DirectoryBlocked,
            severity: Severity::Critical,
            state: AlertState::Resolved,
            started_at: at(0),
            ended_at: Some(at(4)),
            count: 3,
        }]
    );
    // On the wire: a resolve carries ended_at; a firing event has no such key.
    let wire = serde_json::to_value(&resolved[0]).unwrap();
    assert_eq!(
        wire,
        json!({"name": "directory_blocked", "severity": "critical", "state": "resolved",
               "started_at": "2026-10-17T04:00:00Z", "ended_at": "2026-10-17T04:04:00Z", "count": 3})
    );
    let firing = serde_json::to_value(&steps[1][0]).unwrap();
    assert!(firing.get("ended_at").is_none(), "{firing}");
}

#[test]
fn a_change_of_severity_is_sent_at_once_as_the_same_alert() {
    let mut ev = Evaluator::new();
    let steps = run(
        &mut ev,
        &[disk(0.90), disk(0.90), disk(0.97), disk(0.97), disk(0.90)],
    );
    assert_eq!(steps[1][0].severity, Severity::Warning);
    assert_eq!(steps[2].len(), 1, "escalated: sent now");
    let up = &steps[2][0];
    assert_eq!(
        (up.name, up.severity, up.state, up.started_at, up.count),
        (
            AlertName::DiskUsage,
            Severity::Critical,
            AlertState::Firing,
            at(0),
            3
        ),
        "the same alert (name and started_at), its count grown"
    );
    assert!(steps[3].is_empty());
    assert_eq!(steps[4][0].severity, Severity::Warning, "and back down");
    assert_eq!(steps[4][0].started_at, at(0));
}

#[test]
fn a_firing_alert_is_sent_again_every_ten_evaluations_its_count_grown() {
    let mut ev = Evaluator::new();
    let steps = run(&mut ev, &vec![blocked(true); 30]);
    let sent: Vec<(usize, u64)> = steps
        .iter()
        .enumerate()
        .flat_map(|(i, e)| e.iter().map(move |e| (i, e.count)))
        .collect();
    assert_eq!(sent, vec![(1, 2), (11, 12), (21, 22)]);
    assert!(
        steps
            .iter()
            .flatten()
            .all(|e| e.started_at == at(0) && e.state == AlertState::Firing)
    );
}

#[test]
fn nothing_is_sent_while_every_condition_stays_clear() {
    let mut ev = Evaluator::new();
    let gauge = memstore::alerts::firing_gauge();
    for i in 0..60u64 {
        // Traffic with a few errors (under 5%), 19 failed requests when that is all there was, fast
        // answers, half-full disks, a small extraction backlog.
        let r = Readings {
            requests: 19 + i * 1000,
            requests_5xx: 19 + i * 4,
            latency: vec![(0.1, 19 + i * 1000), (f64::INFINITY, 19 + i * 1000)],
            disk_used: Some(0.5),
            directory_blocked: false,
            extraction_backlog: 100,
            commit_failures: 0,
        };
        assert_eq!(ev.step(at(i as i64), &r), vec![], "evaluation {i}");
    }
    assert!(ev.firing().is_empty());
    ev.export(&gauge);
    for name in AlertName::ALL {
        for sev in Severity::ALL {
            assert_eq!(
                gauge
                    .with_label_values(&[name.as_str(), sev.as_str()])
                    .get(),
                0
            );
        }
    }
}

/// Each rule's condition at its thresholds, on what a server's counters gain over the rule's window.
#[test]
fn each_rule_holds_at_its_thresholds() {
    let sev =
        |ev: &mut Evaluator, i: i64, r: &Readings, name: AlertName| ev.conditions(at(i), r)[&name];
    // http_5xx_rate: the share over the last 5 minutes, with 20 requests at least.
    let mut ev = Evaluator::new();
    let http = |n: u64, bad: u64| Readings {
        requests: n,
        requests_5xx: bad,
        ..Default::default()
    };
    assert_eq!(sev(&mut ev, 0, &http(19, 19), AlertName::Http5xxRate), None);
    assert_eq!(sev(&mut ev, 0, &http(100, 5), AlertName::Http5xxRate), None);
    assert_eq!(
        sev(&mut ev, 0, &http(100, 6), AlertName::Http5xxRate),
        Some(Severity::Warning)
    );
    assert_eq!(
        sev(&mut ev, 0, &http(100, 21), AlertName::Http5xxRate),
        Some(Severity::Critical)
    );
    // The window: 100 requests, 50 failed, at minute 0; 100 more, none failed, by minute 5.
    ev.step(at(0), &http(100, 50));
    assert_eq!(
        sev(&mut ev, 4, &http(200, 50), AlertName::Http5xxRate),
        Some(Severity::Critical),
        "within 5 minutes of the failures"
    );
    assert_eq!(
        sev(&mut ev, 5, &http(200, 50), AlertName::Http5xxRate),
        None,
        "the failures fell out of the window"
    );

    // p99_latency, from the request histogram.
    let mut ev = Evaluator::new();
    let timed = |fast: u64, slow_le: f64, slow: u64| Readings {
        latency: vec![
            (0.1, fast),
            (1.0, fast),
            (2.5, fast + if slow_le <= 2.5 { slow } else { 0 }),
            (10.0, fast + slow),
            (f64::INFINITY, fast + slow),
        ],
        ..Default::default()
    };
    assert_eq!(
        sev(&mut ev, 0, &timed(99, 10.0, 1), AlertName::P99Latency),
        None,
        "1 slow request in 100: p99 is under 2 s"
    );
    assert_eq!(
        sev(&mut ev, 0, &timed(97, 2.5, 3), AlertName::P99Latency),
        None,
        "p99 at 2 s exactly"
    );
    assert_eq!(
        sev(&mut ev, 0, &timed(96, 2.5, 4), AlertName::P99Latency),
        Some(Severity::Warning)
    );
    assert_eq!(
        sev(&mut ev, 0, &timed(90, 10.0, 10), AlertName::P99Latency),
        Some(Severity::Critical)
    );
    assert_eq!(
        sev(&mut ev, 0, &timed(0, 10.0, 99), AlertName::P99Latency),
        None,
        "fewer than 100 timed reads"
    );

    // disk_usage.
    for (used, want) in [
        (0.85, None),
        (0.86, Some(Severity::Warning)),
        (0.951, Some(Severity::Critical)),
    ] {
        assert_eq!(
            sev(&mut Evaluator::new(), 0, &disk(used), AlertName::DiskUsage),
            want
        );
    }
    assert_eq!(
        sev(
            &mut Evaluator::new(),
            0,
            &Readings::default(),
            AlertName::DiskUsage
        ),
        None,
        "no disk read"
    );

    // extraction_backlog: above 100 for 15 minutes.
    let mut ev = Evaluator::new();
    let backlog = |n: u64| Readings {
        extraction_backlog: n,
        ..Default::default()
    };
    for i in 0..15 {
        assert_eq!(
            sev(&mut ev, i, &backlog(101), AlertName::ExtractionBacklog),
            None,
            "minute {i}"
        );
    }
    assert_eq!(
        sev(&mut ev, 15, &backlog(101), AlertName::ExtractionBacklog),
        Some(Severity::Warning)
    );
    assert_eq!(
        sev(&mut ev, 16, &backlog(100), AlertName::ExtractionBacklog),
        None
    );
    assert_eq!(
        sev(&mut ev, 17, &backlog(500), AlertName::ExtractionBacklog),
        None,
        "the 15 minutes start over"
    );

    // store_commit_failures: over the last 10 minutes; more than 5 is critical.
    let mut ev = Evaluator::new();
    let failed = |n: u64| Readings {
        commit_failures: n,
        ..Default::default()
    };
    assert_eq!(
        sev(&mut ev, 0, &failed(0), AlertName::StoreCommitFailures),
        None
    );
    assert_eq!(
        sev(&mut ev, 0, &failed(1), AlertName::StoreCommitFailures),
        Some(Severity::Warning)
    );
    assert_eq!(
        sev(&mut ev, 0, &failed(5), AlertName::StoreCommitFailures),
        Some(Severity::Warning)
    );
    assert_eq!(
        sev(&mut ev, 0, &failed(6), AlertName::StoreCommitFailures),
        Some(Severity::Critical)
    );
    ev.step(at(0), &failed(6));
    assert_eq!(
        sev(&mut ev, 9, &failed(6), AlertName::StoreCommitFailures),
        Some(Severity::Critical)
    );
    assert_eq!(
        sev(&mut ev, 10, &failed(6), AlertName::StoreCommitFailures),
        None
    );
}

#[test]
fn the_firing_gauge_shows_each_alert_at_its_severity() {
    let mut ev = Evaluator::new();
    run(&mut ev, &[disk(0.9), disk(0.9)]);
    let g = memstore::alerts::firing_gauge();
    ev.export(&g);
    let at = |n: &str, s: &str| g.with_label_values(&[n, s]).get();
    assert_eq!(at("disk_usage", "warning"), 1);
    assert_eq!(at("disk_usage", "critical"), 0);
    assert_eq!(at("http_5xx_rate", "warning"), 0);
}

fn line(body: Value) -> String {
    json!({"contract": 3, "deployment": "dep-test", "sent_at": "2026-10-17T04:05:26Z",
           "payload": {"channel": "alerts", "body": body}})
    .to_string()
}

fn firing() -> Value {
    json!({"name": "http_5xx_rate", "severity": "warning", "state": "firing",
           "started_at": "2026-10-17T04:00:00Z", "count": 2})
}

#[test]
fn an_alerts_payload_reads_back_as_written() {
    let resolved = json!({"name": "store_commit_failures", "severity": "critical", "state": "resolved",
                          "started_at": "2026-10-17T04:00:00Z", "ended_at": "2026-10-17T04:20:00Z",
                          "count": 19});
    let body = json!({"events": [firing(), resolved]});
    assert_eq!(check(&line(body.clone())).unwrap(), 1);
    let e: memstore::telemetry::Envelope = serde_json::from_str(&line(body.clone())).unwrap();
    let memstore::telemetry::Payload::Alerts(a) = &e.payload else {
        panic!("{:?}", e.payload)
    };
    assert_eq!(a.events[0].name, AlertName::Http5xxRate);
    assert_eq!(serde_json::to_value(&e.payload).unwrap()["body"], body);
    for name in [
        "store_commit_failures",
    ] {
        let mut ev = firing();
        ev["name"] = json!(name);
        assert_eq!(check(&line(json!({"events": [ev]}))).unwrap(), 1, "{name}");
    }
}

#[test]
fn an_alerts_payload_outside_the_contract_is_refused() {
    let refused = |body: Value, why: &str| {
        let err = check(&line(body.clone())).unwrap_err().to_string();
        assert!(err.contains(why), "{body}: {err}");
    };
    let with = |k: &str, v: Value| {
        let mut e = firing();
        e[k] = v;
        json!({"events": [e]})
    };
    refused(with("host", json!("db-1")), "unknown field `host`");
    refused(
        with("name", json!("cpu_usage")),
        "unknown variant `cpu_usage`",
    );
    refused(with("severity", json!("info")), "unknown variant `info`");
    refused(with("state", json!("pending")), "unknown variant `pending`");
    refused(with("count", json!(-1)), "invalid value");
    refused(
        with("started_at", json!("yesterday")),
        "input contains invalid characters",
    );
    refused(
        with("ended_at", json!("2026-10-17T04:20:00Z")),
        "only a resolved one",
    );
    refused(with("ended_at", Value::Null), "invalid type: null");
    refused(with("state", json!("resolved")), "only a resolved one");
    refused(json!({"events": []}), "1 to 64 events");
    refused(json!({"events": vec![firing(); 65]}), "1 to 64 events");
    refused(
        json!({"events": [firing()], "org": "acme"}),
        "unknown field `org`",
    );
    assert_eq!(
        check(&line(json!({"events": vec![firing(); 64]}))).unwrap(),
        1
    );
}

#[test]
fn the_schema_closes_the_alerts_channel() {
    let v = memstore::telemetry::schema();
    let ev = &v["$defs"]["AlertEvent"];
    assert_eq!(ev["additionalProperties"], false, "{ev}");
    let mut required: Vec<&str> = ev["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    required.sort();
    assert_eq!(
        required,
        ["count", "name", "severity", "started_at", "state"]
    );
    assert_eq!(ev["then"]["required"], json!(["ended_at"]), "{ev}");
    let names = &v["$defs"]["AlertName"]["enum"];
    assert_eq!(
        names,
        &json!([
        ]),
        "{v}"
    );
    let a = &v["$defs"]["Alerts"];
    assert_eq!(a["additionalProperties"], false);
    assert_eq!(
        (
            &a["properties"]["events"]["minItems"],
            &a["properties"]["events"]["maxItems"]
        ),
        (&json!(1), &json!(64))
    );
}
