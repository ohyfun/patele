/// Body pids whose end the gateway must fail (`end_body_process`): the
/// only way to exercise a failed kill without a process patele cannot
/// signal. Keyed by pid so parallel tests never see each other's.
pub(super) static FAIL_BODY_END_PIDS: std::sync::Mutex<Vec<u32>> =
    std::sync::Mutex::new(Vec::new());
/// Body pids whose end takes 300 ms, so a test can drop its caller mid-kill.
pub(super) static SLOW_BODY_END_PIDS: std::sync::Mutex<Vec<u32>> =
    std::sync::Mutex::new(Vec::new());

use super::*;
use futures::stream::BoxStream;
use patele_harness::{
    ChoiceOption, ContextSource, ContextUsage, ExecutionMode, HarnessError, ThreadItem,
    ThreadStatus, TurnId,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex;

fn agent_msg(kind: fn(ThreadItem) -> ThreadEvent, text: &str) -> ThreadEvent {
    kind(ThreadItem {
        id: "i1".into(),
        details: ThreadItemDetails::AgentMessage(text.into()),
    })
}

fn capacity_candidate(sid: &str, idle: bool, last_active: &str) -> LiveCapacityCandidate {
    LiveCapacityCandidate {
        sid: sid.to_string(),
        idle,
        last_active: last_active.to_string(),
    }
}

/// RFC3339 timestamp `secs_ago` seconds in the past — matches
/// `meta.json.last_active`'s format, which sorts correctly as a plain
/// string (the property `select_live_capacity_eviction` relies on).
fn capacity_ts(secs_ago: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::seconds(secs_ago)).to_rfc3339()
}

fn parse_new(args: &str) -> Result<NewSessionArgs> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    parse_new_command_args(&tokens)
}

/// The historical `/new` shapes must keep parsing byte-identically after
/// the `key=value` facets were added — the tuning tokens are additive, not
/// a new grammar.
#[test]
fn new_command_keeps_its_vendor_role_flag_grammar() {
    let bare = parse_new("").unwrap();
    assert_eq!(
        bare.vendor,
        patele_harness::default_vendor(),
        "omitted vendor ⇒ preferred installed backend (pi-bolt when present, else pi)"
    );
    assert_eq!(bare.role, "", "no role token ⇒ roleless");
    assert_eq!(bare.permission_mode, PermissionMode::Skip);
    assert_eq!(bare.protocol, SessionProtocol::StreamJson);
    assert_eq!(bare.tuning, SpawnTuning::default());

    let roled = parse_new("pi reviewer").unwrap();
    assert_eq!(roled.role, "reviewer");
    assert_eq!(roled.permission_mode, PermissionMode::Skip);

    // Both Pi-compatible backends are addressable explicitly.
    let bolt = parse_new("pi-bolt reviewer").unwrap();
    assert_eq!(bolt.vendor, AgentVendor::PiBolt);
    assert_eq!(bolt.role, "reviewer");

    // Pi RPC is canonical stream-json at the gateway boundary whatever
    // was typed — a `terminal` flag is a no-op, not an error.
    assert_eq!(
        parse_new("pi terminal").unwrap().protocol,
        SessionProtocol::StreamJson
    );

    // Every other vendor token is rejected honestly: this fork drives
    // pi only, and a mistyped vendor must never silently become a role.
    for bad in ["claude", "codex", "grok", "opencode", "kimi", "dsh", "agy"] {
        let err = parse_new(bad).unwrap_err().to_string();
        assert!(err.contains("unknown vendor"), "{bad}: {err}");
    }
}

/// `model=` / `effort=` are order-free and reach [`SpawnTuning`] verbatim
/// — no vendor filtering, no normalization of the vendor's own token
/// vocabulary. The short forms exist because these are typed on a phone.
#[test]
fn new_command_parses_order_free_model_and_effort_tokens() {
    for args in [
        "pi effort=max model=anthropic/claude-sonnet-4-5 reviewer",
        "pi reviewer model=anthropic/claude-sonnet-4-5 effort=max",
        "pi model=anthropic/claude-sonnet-4-5 reviewer effort=max",
        "pi e=max reviewer m=anthropic/claude-sonnet-4-5",
    ] {
        let parsed = parse_new(args).unwrap();
        assert_eq!(parsed.role, "reviewer", "{args}");
        assert_eq!(parsed.vendor, AgentVendor::Pi, "{args}");
        assert_eq!(
            parsed.tuning,
            SpawnTuning {
                mode: None,
                model: Some("anthropic/claude-sonnet-4-5".to_string()),
                effort: Some("max".to_string()),
            },
            "{args}"
        );
    }

    // A token patele has never heard of still rides through: the vendor
    // owns the verdict on its own value set.
    assert_eq!(
        parse_new("pi effort=ludicrous").unwrap().tuning.effort,
        Some("ludicrous".to_string())
    );
}

/// A mistyped key must NOT fall through to the role arm: `/new modle=opus`
/// silently becoming role `modle=opus` is the same class of failure as a
/// silently dropped effort — the user asked for something and got
/// something else without being told.
#[test]
fn new_command_rejects_unknown_keys_with_an_honest_syntax_line() {
    let err = parse_new("pi modle=opus").unwrap_err().to_string();
    assert!(err.contains("unknown option `modle=`"), "{err}");
    assert!(err.contains("model=<id>"), "{err}");
    assert!(err.contains("effort=<level>"), "{err}");
    assert!(err.contains(NEW_COMMAND_SYNTAX), "{err}");

    let err = parse_new("pi model=").unwrap_err().to_string();
    assert!(err.contains("has no value"), "{err}");
    assert!(err.contains(NEW_COMMAND_SYNTAX), "{err}");

    // A second bare token is still the pre-existing "one role" error, now
    // carrying the same syntax line.
    let err = parse_new("pi reviewer auditor").unwrap_err().to_string();
    assert!(err.contains("unexpected token `auditor`"), "{err}");
    assert!(err.contains(NEW_COMMAND_SYNTAX), "{err}");
}

/// The menu/help entry must teach the tuning tokens: a facet nobody can
/// discover is a facet nobody uses.
#[test]
fn new_command_help_advertises_model_and_effort() {
    let spec = GATEWAY_COMMANDS
        .iter()
        .find(|c| c.name == "/new")
        .expect("/new is a gateway command");
    let hint = spec.arg_hint.expect("/new takes args");
    assert!(hint.contains("pi"), "{hint}");
    assert!(hint.contains("model=<id>"), "{hint}");
    assert!(hint.contains("effort=<level>"), "{hint}");
    assert!(NEW_COMMAND_SYNTAX.contains("pi"), "{NEW_COMMAND_SYNTAX}");
}

#[test]
fn capacity_eviction_prefers_idle_over_busy_even_if_more_recently_active() {
    let candidates = vec![
        capacity_candidate("idle-recent", true, &capacity_ts(1)),
        capacity_candidate("busy-older", false, &capacity_ts(100)),
    ];
    assert_eq!(
        select_live_capacity_eviction(&candidates, &HashSet::new()).as_deref(),
        Some("idle-recent"),
        "idle is preferred for eviction even over a busier-but-older session"
    );
}

#[test]
fn capacity_eviction_prefers_oldest_last_active_among_idle() {
    let candidates = vec![
        capacity_candidate("idle-new", true, &capacity_ts(5)),
        capacity_candidate("idle-old", true, &capacity_ts(20)),
    ];
    assert_eq!(
        select_live_capacity_eviction(&candidates, &HashSet::new()).as_deref(),
        Some("idle-old")
    );
}

/// THE BUG FIX — a candidate with no readable `last_active` (empty: no
/// meta, or a meta that never completed a turn) must be treated as the
/// OLDEST (most evictable), never the newest. The prior `Instant`-based
/// design treated its "no signal yet" case (`None`) as newest — correct
/// for a session that TRULY just spawned, but also hit by every
/// REBUILT/RESTORED session (daemon restart, cold `/use` resume), whose
/// in-process clock resets to `None` regardless of how stale its real
/// history was. That made a long-dormant-but-still-live session
/// PERMANENTLY eviction-immune while genuinely-recent sessions were
/// evicted around it. Reading `last_active` from disk (refreshed on every
/// completed turn, survives restarts) fixes the common case; this test
/// locks the remaining fallback to fail toward evictable, not immunity.
#[test]
fn capacity_eviction_treats_missing_last_active_as_oldest_not_newest() {
    let candidates = vec![
        capacity_candidate("has-recent-real-activity", true, &capacity_ts(10)),
        capacity_candidate("no-meta-signal", true, ""),
    ];
    assert_eq!(
        select_live_capacity_eviction(&candidates, &HashSet::new()).as_deref(),
        Some("no-meta-signal"),
        "a blank/unreadable last_active must be evicted BEFORE a session with real recent activity"
    );
}

#[test]
fn capacity_eviction_falls_back_to_busy_oldest() {
    let candidates = vec![
        capacity_candidate("busy-new", false, &capacity_ts(2)),
        capacity_candidate("busy-old", false, &capacity_ts(30)),
    ];
    assert_eq!(
        select_live_capacity_eviction(&candidates, &HashSet::new()).as_deref(),
        Some("busy-old")
    );
}

#[test]
fn capacity_eviction_respects_excluded_sids() {
    let candidates = vec![
        capacity_candidate("excluded", true, &capacity_ts(60)),
        capacity_candidate("parent", true, &capacity_ts(40)),
        capacity_candidate("eligible", true, &capacity_ts(10)),
    ];
    let excluded = HashSet::from(["parent".to_string(), "excluded".to_string()]);
    assert_eq!(
        select_live_capacity_eviction(&candidates, &excluded).as_deref(),
        Some("eligible")
    );
}

#[test]
fn capacity_eviction_returns_none_when_all_candidates_are_excluded() {
    let candidates = vec![
        capacity_candidate("s1", true, &capacity_ts(0)),
        capacity_candidate("s2", false, ""),
    ];
    let excluded = HashSet::from(["s1".to_string(), "s2".to_string()]);
    assert_eq!(select_live_capacity_eviction(&candidates, &excluded), None);
}

#[tokio::test]
async fn spawn_at_capacity_evicts_lru_idle_and_admits_new_session() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    gateway.set_sessions_config(patele_core::SessionsConfig {
        max_live: 2,
        ..Default::default()
    });

    let first = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let second = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    gateway.sessions.get_mut(&second).unwrap().parent_sid = Some(first.clone());
    assert_eq!(
        gateway.live_capacity_exclusions("s3", Some(&second)),
        vec!["s3".to_string(), second.clone(), first.clone()]
    );
    gateway.sessions.get_mut(&second).unwrap().parent_sid = None;
    // Eviction ranks on the PERSISTED `meta.json.last_active` (not an
    // in-process clock — see `LiveCapacityCandidate`), so seed it on disk:
    // `first` older, `second` more recent.
    for (sid, secs_ago) in [(&first, 30i64), (&second, 5)] {
        let mut meta = read_session_meta(tmp.path(), sid).unwrap();
        meta.last_active = (chrono::Utc::now() - chrono::Duration::seconds(secs_ago)).to_rfc3339();
        write_session_meta(tmp.path(), &meta).unwrap();
    }

    let mut events = gateway.subscribe_events();
    let third = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;

    assert!(!gateway.sessions.contains_key(&first));
    assert!(gateway.sessions.contains_key(&second));
    assert!(gateway.sessions.contains_key(&third));
    assert_eq!(gateway.sessions.len(), 2);
    let event = events.recv().await.unwrap();
    assert_eq!(event.sid.as_deref(), Some(first.as_str()));
    assert!(matches!(
        event.kind,
        GatewayEventKind::SessionLifecycle { ref state, ref reason }
            if state == "evicted" && reason == "capacity"
    ));
}

// ── idle release (the primary residency policy) ─────────────────────────

/// Idle release is what makes a fleet of 10–30 sessions affordable: a
/// session nobody has spoken to past its harness's TTL gives up its vendor
/// process, and — the load-bearing half — the chat that was driving it
/// KEEPS pointing at it, so the next plain message resumes the SAME sid
/// instead of silently opening a new session on a fresh context.
/// Issue #210 follow-up: one session whose release panics costs that
/// session's release, not every session after it on every pass.
#[tokio::test]
async fn idle_release_tick_releases_the_rest_when_one_row_panics() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha);
    gateway.enable_persistence(tmp.path()).unwrap();
    gateway.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 60,
        ..Default::default()
    });
    for chat in ["chat-1", "chat-2"] {
        gateway
            .handle_text("mock", chat, "alice", "hello")
            .await
            .unwrap();
    }
    for sid in ["s1", "s2"] {
        gateway.settle_turn_for_tests(sid);
        gateway.backdate_residency_for_tests(sid, std::time::Duration::from_secs(120));
    }
    let poison = gateway.sessions["s1"].thread.identity.clone();
    fake.panic_running_tasks_for.lock().unwrap().insert(poison);

    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    assert_eq!(Gateway::idle_release_tick(&gateway).await, vec!["s2"]);
    assert!(gateway.lock().await.is_session_live("s1"));
}

#[tokio::test]
async fn idle_release_frees_the_process_and_the_next_message_resumes_the_same_sid() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha);
    gateway.enable_persistence(tmp.path()).unwrap();
    gateway.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 60,
        ..Default::default()
    });
    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "hello")
        .await
        .unwrap();
    assert_eq!(reply.len(), 1);
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
    // The fake emits no turn boundary, so close the turn by hand — exactly
    // what the pump's `TurnCompleted` does after a real answer.
    *gateway
        .sessions
        .get("s1")
        .unwrap()
        .turn_started_at
        .lock()
        .unwrap() = None;

    // Not yet idle: a fresh session is never released out from under its user.
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    assert!(Gateway::idle_release_tick(&gateway).await.is_empty());
    assert!(gateway.lock().await.is_session_live("s1"));

    // Past the TTL.
    gateway
        .lock()
        .await
        .backdate_residency_for_tests("s1", std::time::Duration::from_secs(120));
    let mut events = gateway.lock().await.subscribe_events();
    assert_eq!(Gateway::idle_release_tick(&gateway).await, vec!["s1"]);
    {
        let g = gateway.lock().await;
        assert!(!g.is_session_live("s1"));
        assert_eq!(g.session_residency("s1"), Some("released"));
        // The FOCUS survives — only an explicit stop drops routes.
        assert_eq!(
            g.current_session.values().first().cloned(),
            Some("s1".to_string())
        );
    }
    let event = events.recv().await.unwrap();
    assert_eq!(event.sid.as_deref(), Some("s1"));
    assert!(matches!(
        event.kind,
        GatewayEventKind::SessionLifecycle { ref state, ref reason }
            if state == "evicted" && reason == "idle"
    ));

    // The next plain message resumes THAT sid — no new session is minted.
    let reply = gateway
        .lock()
        .await
        .handle_text("mock", "chat-1", "alice", "still here?")
        .await
        .unwrap();
    assert_eq!(reply, vec!["alpha--s1 echo: still here?"]);
    let g = gateway.lock().await;
    assert!(g.is_session_live("s1"));
    assert_eq!(g.session_residency("s1"), Some("resident"));
    assert_eq!(g.next_session, 1, "no new sid was minted");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 2, "one cold resume");
}

/// Everything that means "this process is still carrying work" holds the
/// release off: a turn in flight, an outstanding HITL approval, and a
/// turn-OUTLIVING background task (the vendor's own answer, via
/// `RunningTask::outlives_turn` — the same authority `/status` uses).
/// `idle_release_secs: 0` disables the policy entirely.
#[tokio::test]
async fn idle_release_never_lets_go_of_a_session_that_is_still_working() {
    // (a) a background task the vendor reports as outliving its turn.
    let tmp = tempfile::TempDir::new().unwrap();
    let busy = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_background_task());
    let mut gateway = Gateway::new(busy, "alpha", tmp.path());
    gateway.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 1,
        ..Default::default()
    });
    let sid = spawn_managed(&mut gateway).await;
    gateway.backdate_residency_for_tests(&sid, std::time::Duration::from_secs(600));
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    assert!(
        Gateway::idle_release_tick(&gateway).await.is_empty(),
        "a running background task keeps the process"
    );

    // (b) a turn in flight.
    let tmp2 = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gw2 = Gateway::new(fake, "alpha", tmp2.path());
    gw2.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 1,
        ..Default::default()
    });
    let sid2 = spawn_managed(&mut gw2).await;
    *gw2.sessions
        .get(&sid2)
        .unwrap()
        .turn_started_at
        .lock()
        .unwrap() = Some(Instant::now());
    gw2.backdate_residency_for_tests(&sid2, std::time::Duration::from_secs(600));
    let gw2 = Arc::new(tokio::sync::Mutex::new(gw2));
    assert!(
        Gateway::idle_release_tick(&gw2).await.is_empty(),
        "a turn in flight keeps the process"
    );
    // …and with the turn closed it goes.
    *gw2.lock()
        .await
        .sessions
        .get(&sid2)
        .unwrap()
        .turn_started_at
        .lock()
        .unwrap() = None;
    assert_eq!(Gateway::idle_release_tick(&gw2).await, vec![sid2.clone()]);

    // (c) `0` disables the policy: an ancient session stays resident.
    let tmp3 = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gw3 = Gateway::new(fake, "alpha", tmp3.path());
    gw3.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 0,
        ..Default::default()
    });
    let sid3 = spawn_managed(&mut gw3).await;
    gw3.backdate_residency_for_tests(&sid3, std::time::Duration::from_secs(86_400));
    let gw3 = Arc::new(tokio::sync::Mutex::new(gw3));
    assert!(Gateway::idle_release_tick(&gw3).await.is_empty());
}

/// Prompt-cache TTL is a VENDOR fact, so the per-harness override wins over
/// the global window.
#[tokio::test]
async fn idle_release_honours_the_per_harness_override() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    gateway.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 3600,
        idle_release_by_vendor: std::collections::BTreeMap::from([("pi".into(), 30)]),
        ..Default::default()
    });
    let sid = spawn_managed(&mut gateway).await;
    gateway.backdate_residency_for_tests(&sid, std::time::Duration::from_secs(60));
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    assert_eq!(
        Gateway::idle_release_tick(&gateway).await,
        vec![sid],
        "60s idle beats pi's 30s override even though the global TTL is an hour"
    );
}

/// Capacity eviction and idle release are the same release: neither may
/// drop the chat's focus. This was the bug — an eviction scrubbed
/// `current_session`, so the chat's next plain message opened a BRAND NEW
/// session while the one the user was mid-conversation with sat on disk.
#[tokio::test]
async fn capacity_eviction_keeps_the_chat_focus_so_the_next_message_resumes_the_same_sid() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha);
    gateway.enable_persistence(tmp.path()).unwrap();
    gateway.set_sessions_config(patele_core::SessionsConfig {
        max_live: 1,
        idle_release_secs: 0,
        ..Default::default()
    });
    gateway
        .handle_text("mock", "chat-1", "alice", "first")
        .await
        .unwrap();
    assert!(gateway.is_session_live("s1"));

    // A second chat's session forces s1 out on capacity.
    gateway
        .handle_text("mock", "chat-2", "bob", "second")
        .await
        .unwrap();
    assert!(
        !gateway.is_session_live("s1"),
        "s1 was evicted for capacity"
    );
    assert_eq!(gateway.session_residency("s1"), Some("released"));
    assert_eq!(
        gateway
            .current_session
            .get(&ChatKey::new("mock", "chat-1", "alice")),
        Some("s1".to_string()),
        "capacity eviction must not drop the chat's focus"
    );

    // chat-1 speaks again → the SAME sid comes back.
    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "again")
        .await
        .unwrap();
    assert_eq!(reply, vec!["alpha--s1 echo: again"]);
    assert!(gateway.is_session_live("s1"));
}

/// `agent` funnels into the same submit core, so dispatching to
/// a released sid resumes it rather than failing or minting a twin.
#[tokio::test]
async fn dispatch_to_a_released_session_resumes_it_in_place() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 1,
        ..Default::default()
    });
    let sid = spawn_managed(&mut gateway).await;
    gateway.backdate_residency_for_tests(&sid, std::time::Duration::from_secs(600));
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    assert_eq!(
        Gateway::idle_release_tick(&gateway).await,
        vec![sid.clone()]
    );

    let mut guard = gateway.lock().await;
    guard
        .submit_to_sid(&sid, "pick this back up".into())
        .await
        .unwrap();
    assert_eq!(guard.session_residency(&sid), Some("resident"));
    assert_eq!(guard.next_session, 1, "no new sid was minted");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 2);
}

/// The card layout is one function of the facts: every optional block is
/// keyed on its fact being present — never on residency — in this order.
/// Locks the shape once so no state-specific twin can drift from it.
#[test]
fn status_card_lays_out_every_block_once_in_order() {
    let card = StatusCard {
        slug: "alpha".into(),
        sid: "s7".into(),
        title: Some("fix the thing".into()),
        run_state: StatusRunState::Released,
        metrics: patele_harness::TurnStatus {
            model: Some("claude-sonnet-5".into()),
            context: Some(ContextUsage::known(62, 100, ContextSource::Derived)),
            turn: 25,
            cost_usd: None,
            tokens_total: Some(86_100_000),
        },
        vendor: AgentVendor::Pi,
        effort: Some("xhigh".into()),
        role: String::new(),
        dir: Some(PathBuf::from("/tmp/excore")),
        resume: Some("03b8d60b-5dc6-45d0-a15d-be03bb713d0e".into()),
        running: Vec::new(),
        narration: Some(patele_harness::PartialNarration {
            exec_turn_id: Some("turn-7".into()),
            text: "进度:三处已修\n两处待裁".into(),
            omitted_chars: 1_800,
        }),
        goal: Some(patele_harness::GoalStatus {
            condition: "all green".into(),
            met: false,
            state: None,
        }),
        stop_hook_blocks: Some(46),
        children: vec![StatusChild {
            sid: "s8".into(),
            vendor: AgentVendor::Pi,
            activity: "working".into(),
            title: "grep the tree".into(),
        }],
        deeper_descendants: 2,
        same_project_others: 3,
        visible_projects: 8,
    };
    assert_eq!(
        card.render(),
        "🧭 → alpha/s7 「fix the thing」\n\
         📍 💤 released · ctx 62% · turn 25 · 86.1M tok\n   \
         pi claude-sonnet-5 · xhigh\n   \
         📁 /tmp/excore\n   \
         resume 03b8d60b-5dc6-45d0-a15d-be03bb713d0e\n   \
         💬 …进度:三处已修 两处待裁\n   \
         🎯 all green · Stop hook 近 1h 拒停 46 次,turn 无法结束 → /goal clear\n   \
         👥 直接子会话:\n      \
         · s8 · pi · 🟡 working · grep the tree\n      \
         … 另有 2 个更深后代\n   \
         ↓ 本项目其他 3 个会话 → /sessions\n   \
         ↓ 所有 8 个项目 → /projects"
    );
    // A goal the vendor has STOPPED advancing says so, or "set but quiet"
    // is indistinguishable from "being worked on" (legacy harness reports
    // blocked/paused/usage-limited; pi's equivalent is the Stop-hook
    // counter above).
    let stalled = StatusCard {
        goal: Some(patele_harness::GoalStatus {
            condition: "all green".into(),
            met: false,
            state: Some("usage_limited".into()),
        }),
        stop_hook_blocks: None,
        ..card.clone()
    };
    assert!(
        stalled
            .render()
            .contains("\n   🎯 all green · usage_limited(已停止推进)"),
        "{}",
        stalled.render()
    );

    // A bare card (roleless, no effort, nothing mapped, nothing running)
    // still ends with the footer — the one line every reader gets.
    let bare = StatusCard {
        title: None,
        run_state: StatusRunState::Idle,
        metrics: patele_harness::TurnStatus {
            model: None,
            context: None,
            turn: 0,
            cost_usd: None,
            tokens_total: None,
        },
        effort: None,
        dir: None,
        resume: None,
        narration: None,
        goal: None,
        stop_hook_blocks: None,
        children: Vec::new(),
        deeper_descendants: 0,
        same_project_others: 0,
        visible_projects: 1,
        ..card
    };
    assert_eq!(
        bare.render(),
        "🧭 → alpha/s7\n📍 🟢 idle · turn 0\n   pi\n   resume —\n   ↓ 所有 1 个项目 → /projects"
    );
    assert_eq!(
        StatusRunState::Working {
            elapsed: std::time::Duration::from_secs(65)
        }
        .render(),
        "🔵 working 1m5s"
    );
    assert_eq!(
        StatusRunState::Stuck {
            silent: std::time::Duration::from_secs(360)
        }
        .render(),
        "🔴 STUCK 6m silent"
    );
}

/// An explicit stop works on a RELEASED sid — the user's decision has to
/// stick, or the very next message would resume the session they just
/// ended. Idempotent; only a sid that does not exist at all is an error.
#[tokio::test]
async fn stop_on_a_released_session_is_durable_and_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.clone());
    gateway.enable_persistence(tmp.path()).unwrap();
    gateway.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 1,
        ..Default::default()
    });
    gateway
        .handle_text("mock", "chat-1", "alice", "hello")
        .await
        .unwrap();
    *gateway
        .sessions
        .get("s1")
        .unwrap()
        .turn_started_at
        .lock()
        .unwrap() = None;
    gateway.backdate_residency_for_tests("s1", std::time::Duration::from_secs(600));
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    assert_eq!(Gateway::idle_release_tick(&gateway).await, vec!["s1"]);

    let mut guard = gateway.lock().await;
    let mut events = guard.subscribe_events();
    guard.stop_session_detached("s1").await.unwrap();
    assert_eq!(guard.session_residency("s1"), Some("stopped"));
    assert!(
        read_session_meta(&alpha, "s1")
            .unwrap()
            .stopped_at
            .is_some(),
        "the stop is recorded in meta.json, not just in memory"
    );
    assert!(
        guard.current_session.is_empty(),
        "an EXPLICIT stop drops the chat focus (unlike a release)"
    );
    assert!(guard.released_session_views(None).is_empty());
    let event = events.recv().await.unwrap();
    assert!(matches!(
        event.kind,
        GatewayEventKind::SessionLifecycle { ref state, .. } if state == "stopped"
    ));

    // Idempotent; unknown sid still errors so the API can 404.
    guard.stop_session_detached("s1").await.unwrap();
    assert!(guard.stop_session_detached("s404").await.is_err());
    // A stopped session does not come back on its own: the next message
    // opens a NEW sid rather than resuming the one the user ended.
    let reply = guard
        .handle_text("mock", "chat-1", "alice", "new topic")
        .await
        .unwrap();
    assert_eq!(reply, vec!["alpha--s2 echo: new topic"]);
    assert_eq!(guard.session_residency("s1"), Some("stopped"));
}

/// Resuming a stopped session clears the marker — a session being driven
/// again is not stopped. Written once, at the shared rebuild apply point.
#[tokio::test]
async fn resuming_a_stopped_session_clears_the_stop_marker() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    let sid = spawn_managed(&mut gateway).await;
    gateway.stop_session_detached(&sid).await.unwrap();
    assert_eq!(gateway.session_residency(&sid), Some("stopped"));

    gateway
        .resume_stopped_session(&sid, "user:web-api", None)
        .await
        .unwrap();
    assert_eq!(gateway.session_residency(&sid), Some("resident"));
    assert!(read_session_meta(tmp.path(), &sid)
        .unwrap()
        .stopped_at
        .is_none());
}

// ── external ledger nodes (hand-started clients) ──────────────────────────

/// A roleless managed session in project `alpha` — the foil every external
/// node assertion below is measured against.
async fn spawn_managed(gateway: &mut Gateway) -> String {
    gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
}

/// A hand-started client joins ONE sid namespace: its node cannot collide
/// with a managed spawn before or after it, and it lands a real `meta.json`
/// marked external (which is what makes it a delegation parent instead of an
/// anonymous caller whose children mount as roots).
#[tokio::test]
async fn external_node_gets_its_own_monotonic_sid_and_ledger_row() {
    use patele_harness::execution::session_meta::{session_meta_path, ManagedBy};

    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());

    let before = spawn_managed(&mut gateway).await;
    let node = gateway
        .register_external_node("alpha", "user:web-api", "pi/1.10.0")
        .unwrap();
    let after = spawn_managed(&mut gateway).await;
    assert_eq!(
        [before.as_str(), node.as_str(), after.as_str()],
        ["s1", "s2", "s3"],
        "one monotonic namespace shared with managed spawns"
    );

    let meta = read_session_meta(tmp.path(), &node).unwrap();
    assert_eq!(meta.managed_by, ManagedBy::External);
    assert!(!meta.managed_by.is_driveable());
    assert_eq!(meta.slug, "alpha");
    assert_eq!(
        meta.owner, "user:web-api",
        "identity comes from the credential"
    );
    assert_eq!(meta.vendor, AgentVendor::Pi, "vendor from clientInfo");
    assert!(meta.vendor_uuid.is_empty(), "no native session id is known");
    let raw = std::fs::read_to_string(session_meta_path(tmp.path(), &node)).unwrap();
    assert!(raw.contains("\"managed_by\": \"external\""), "{raw}");

    // The whole point: a ledger row WITHOUT a live-map row.
    assert!(!gateway.is_session_live(&node));
    assert!(gateway.is_external_node(&node));
    assert!(!gateway.is_external_node(&before));
    assert_eq!(gateway.external_node(&node).map(|m| m.sid), Some(node));
    assert!(gateway.external_node(&before).is_none());

    // An unregistered project is refused, and refusal burns no sid.
    assert!(gateway
        .register_external_node("nope", "user:web-api", "pi")
        .is_err());
    assert_eq!(spawn_managed(&mut gateway).await, "s4");
}

/// `driveable` is the one bit every consumer gates drive affordances on:
/// true for a managed session, false for a client whose own operator drives
/// it. The external row invents nothing it cannot observe.
#[tokio::test]
async fn session_views_marks_only_managed_sessions_driveable() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());

    let managed = spawn_managed(&mut gateway).await;
    let node = gateway
        .register_external_node("alpha", "user:web-api", "pi/1.10.0")
        .unwrap();

    let views = gateway.session_views();
    assert_eq!(views.len(), 2, "one listing, both kinds of session");
    let m = views.iter().find(|v| v.sid == managed).unwrap();
    assert!(m.driveable);
    assert_eq!(m.status, "live");
    let n = views.iter().find(|v| v.sid == node).unwrap();
    assert!(!n.driveable);
    assert_eq!(n.project, "alpha");
    assert_eq!(n.vendor, "pi");
    assert!(n.role.is_empty(), "patele projected no role onto it");
    assert!(!n.current, "patele routes no chat to it");
    assert_eq!(n.status, "idle", "never claims to be working");
    assert_eq!(n.title.as_deref(), Some("pi/1.10.0"));
    assert!(!n.last_active.is_empty());
    assert!(
        n.last_activity_seconds.is_some(),
        "recency is derived from meta.last_active"
    );
    assert_eq!(
        (n.cost_usd, n.tokens_total, n.turn_count),
        (None, None, 0),
        "no cost, token or turn fabrication"
    );

    // A payload written before the field existed described a managed
    // session, so it must read back driveable.
    let legacy: SessionView = serde_json::from_str(
        r#"{"sid":"s9","project":"alpha","role":"","vendor":"claude","current":true,"status":"live"}"#,
    )
    .unwrap();
    assert!(legacy.driveable);
}

#[tokio::test]
async fn repeated_session_views_do_not_read_live_session_meta_from_disk() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    gateway.set_sessions_config(patele_core::SessionsConfig {
        max_live: 8,
        ..Default::default()
    });
    for _ in 0..6 {
        spawn_managed(&mut gateway).await;
    }
    assert_eq!(gateway.session_views().len(), 6);
    let reads = gateway.session_catalog_disk_reads();

    for _ in 0..10 {
        let views = gateway.session_views();
        assert_eq!(views.len(), 6);
        assert!(views.iter().all(|view| !view.created_at.is_empty()));
    }
    assert_eq!(
        gateway.session_catalog_disk_reads(),
        reads,
        "catalog-backed live views must remain pure in-memory snapshots"
    );
}

/// The reason external nodes exist: a child spawned BY a hand-started agent
/// hangs under it instead of mounting as a root. `agent_read`'s tree is
/// built purely from `parent_sid` over `session_views()`, and roots are rows
/// whose parent is absent from the set — so both rows being present with the
/// right linkage is exactly the tree property.
#[tokio::test]
async fn a_managed_child_stays_under_its_external_parent_in_session_views() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());

    let parent = gateway
        .register_external_node("alpha", "user:web-api", "pi/1.10.0")
        .unwrap();
    let child = spawn_managed(&mut gateway).await;
    // The lineage `agent` records for a delegated child.
    {
        let session = gateway.sessions.get_mut(&child).unwrap();
        session.parent_sid = Some(parent.clone());
        session.delegation_depth = 1;
    }

    let views = gateway.session_views();
    let p = views.iter().find(|v| v.sid == parent).unwrap();
    assert!(p.parent_sid.is_none(), "the node itself is a root");
    assert!(!p.driveable);
    let c = views.iter().find(|v| v.sid == child).unwrap();
    assert_eq!(c.parent_sid.as_deref(), Some(parent.as_str()));
    assert_eq!(c.delegation_depth, 1);
    assert!(c.driveable);
    let sids: HashSet<&str> = views.iter().map(|v| v.sid.as_str()).collect();
    assert!(
        sids.contains(parent.as_str()),
        "the child's parent is IN the set, so the tree nests it instead of \
         rooting it: {sids:?}"
    );
}

/// `DELETE` / idle sweep retires the node from the index only. Its
/// `meta.json` stays, exactly like a stopped managed session's, so the
/// delegation history of whatever it spawned still resolves.
#[tokio::test]
async fn close_external_node_removes_it_from_views_and_is_idempotent() {
    use patele_harness::execution::session_meta::ManagedBy;

    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());

    let node = gateway
        .register_external_node("alpha", "user:web-api", "pi/1.10.0")
        .unwrap();
    assert!(gateway.session_views().iter().any(|v| v.sid == node));

    assert!(gateway.close_external_node(&node));
    assert!(!gateway.session_views().iter().any(|v| v.sid == node));
    assert!(!gateway.is_external_node(&node));
    assert!(gateway.external_node(&node).is_none());
    assert!(
        !gateway.close_external_node(&node),
        "a second close is a no-op, not an error"
    );

    assert_eq!(
        read_session_meta(tmp.path(), &node).unwrap().managed_by,
        ManagedBy::External,
        "the ledger row survives the process"
    );
    assert_eq!(
        gateway.project_slug_for_sid(&node).as_deref(),
        Some("alpha"),
        "a retired node still resolves to its project (ACL + audit)"
    );
}

/// An external node is not a capacity subject in either direction: it never
/// occupies a `max_live` slot (patele holds no thread) and is never picked
/// for eviction (there is nothing to stop). Both follow from it not being in
/// `sessions` — this is the fence for anyone tempted to merge the two maps.
#[tokio::test]
async fn an_external_node_is_never_a_capacity_eviction_candidate() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    gateway.set_sessions_config(patele_core::SessionsConfig {
        max_live: 1,
        ..Default::default()
    });

    let node = gateway
        .register_external_node("alpha", "user:web-api", "pi/1.10.0")
        .unwrap();
    let first = spawn_managed(&mut gateway).await;
    assert_eq!(
        gateway.sessions.len(),
        1,
        "the node did not consume the single live slot"
    );
    assert!(gateway.is_external_node(&node));

    // The next admission must take the managed session, never the node.
    let second = spawn_managed(&mut gateway).await;
    assert!(!gateway.sessions.contains_key(&first));
    assert!(gateway.sessions.contains_key(&second));
    assert!(
        gateway.is_external_node(&node),
        "an external node is never an eviction candidate"
    );
    assert_eq!(gateway.session_views().len(), 2, "node + admitted session");

    // The parent-chain protection walks straight through a non-live parent:
    // the external sid is listed (harmless — it is no candidate) and the
    // walk stops there instead of hunting it in `sessions`.
    assert_eq!(
        gateway.live_capacity_exclusions(&second, Some(&node)),
        vec![second.clone(), node.clone()]
    );
}

/// A cold start must not resurrect a hand-started client: its process died
/// with the daemon, so its `meta.json` is audit, not a rebuild instruction —
/// re-spawning a vendor in its place would mint a managed thread wearing
/// another agent's sid. Covers both entries at once: the meta scan (the only
/// restore source that can see external rows — `routing.json.live_sids`
/// never held one) and the on-demand `/use` resume.
#[tokio::test]
async fn cold_start_and_resume_never_rebuild_an_external_node() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();

    let managed;
    let node;
    {
        // No persistence here on purpose: leaving routing.json absent is
        // what routes the restart through the meta.json recovery scan.
        let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
        let mut gateway = Gateway::new(fake, "alpha", &project_dir);
        managed = spawn_managed(&mut gateway).await;
        node = gateway
            .register_external_node("alpha", "user:web-api", "pi/1.10.0")
            .unwrap();
    }

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut restarted = Gateway::new(fake, "alpha", &project_dir);
    restarted.enable_persistence(tmp.path()).unwrap();
    assert_eq!(
        restarted.restore_pending,
        vec![managed.clone()],
        "only the managed session is rebuildable"
    );
    restarted.reconcile_restored_sessions().await;
    // Boot spawns nothing at all now, so "did it resurrect the external
    // node" is asked of the LISTINGS: the managed session is there as a
    // released row, the external one is not — it is neither resident nor
    // resumable, and `released_session_views` filters on the same
    // `is_resumable` predicate the reconcile pass does.
    assert!(
        restarted
            .released_session_views(None)
            .iter()
            .any(|v| v.sid == managed),
        "the managed session is released, not gone"
    );
    assert!(
        !restarted.is_external_node(&node),
        "the external index starts empty; the client re-enrolls if it returns"
    );
    assert!(!restarted.session_views().iter().any(|v| v.sid == node));
    assert!(!restarted
        .released_session_views(None)
        .iter()
        .any(|v| v.sid == node));
    assert!(
        read_session_meta(&project_dir, &node).is_ok(),
        "the ledger row stays on disk as audit"
    );

    // Same line at the on-demand entry (`plan_session_rebuild` is the shared
    // choke point for every rebuild path).
    let err = restarted
        .resume_stopped_session(&node, "web:web-api:web-api", None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("external"), "got: {err}");
    assert!(!restarted.is_session_live(&node), "nothing was spawned");
}

// ─────────────── one sid, one body (2026-08-19) ───────────────

/// Spawn a `sleep` carrying `PATELE_CHAT_SID=<sid>` and record it as the
/// sid's body: a process that "outlived the previous daemon".
fn plant_body(project_dir: &std::path::Path, sid: &str) -> std::process::Child {
    let child = std::process::Command::new("sleep")
        .arg("60")
        .env(patele_harness::execution::session_body::BODY_SID_ENV, sid)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn sleep");
    patele_harness::execution::session_body::record(project_dir, sid, Some(child.id()), "test")
        .unwrap();
    child
}

fn body_gone(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The restore after a daemon restart finds the session's body still
/// running: it does NOT spawn a twin (zero `start_thread`), keeps the chat's
/// focus on the sid, lists it as `detached`, queues a turn behind it, and —
/// once the body has exited — rebuilds the session by sid and drains the
/// queue on the very next watcher tick.
#[tokio::test]
async fn restart_waits_for_a_live_body_instead_of_spawning_a_twin() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();

    let sid;
    {
        let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
        let mut gateway = Gateway::new(fake, "alpha", &project_dir);
        gateway.enable_persistence(tmp.path()).unwrap();
        sid = spawn_managed(&mut gateway).await;
        gateway.current_session.set(&chat, sid.clone());
        gateway.persist_routing().unwrap();
    }
    // The previous daemon is gone; its body is not.
    let mut child = plant_body(&project_dir, &sid);

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut restarted = Gateway::new(fake.clone(), "alpha", &project_dir);
    restarted.enable_persistence(tmp.path()).unwrap();
    assert_eq!(restarted.restore_pending, vec![sid.clone()]);
    restarted.reconcile_restored_sessions().await;

    assert!(!restarted.is_session_live(&sid), "no twin is spawned");
    assert!(restarted.is_session_detached(&sid));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "zero start_thread");
    assert_eq!(
        restarted.current_session.get(&chat),
        Some(sid.clone()),
        "the chat keeps its focus on the detached sid"
    );
    let views = restarted.session_views();
    let row = views.iter().find(|v| v.sid == sid).expect("listed");
    assert_eq!(row.status, "detached");
    assert!(!row.driveable);
    assert_eq!(row.detached.as_ref().map(|d| d.pid), Some(child.id()));

    // A turn queues behind the body instead of spawning.
    let id = restarted
        .submit_to_sid(&sid, "hello after restart".into())
        .await
        .unwrap();
    assert!(id.starts_with("queued-behind-body:"), "got {id}");
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        1
    );
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "still no twin");
    // The IM leg gets the receipt as its reply.
    let replies = restarted
        .submit_to_current(&chat, "", "second message".into())
        .await
        .unwrap();
    assert!(
        replies.iter().any(|r| r.contains("queued")),
        "receipt explains the queue: {replies:?}"
    );
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        2
    );
    // A directive cannot run on a detached body — a readable refusal.
    let err = restarted
        .submit_to_sid(&sid, "/model opus".into())
        .await
        .unwrap_err();
    assert!(is_body_detached_error(&err), "got {err}");

    // The body exits; the watcher rebuilds by sid and drains the queue.
    body_gone(&mut child);
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    Gateway::body_watch_tick(&gateway).await;
    let g = gateway.lock().await;
    assert!(
        g.is_session_live(&sid),
        "rebuilt by sid after the body exited"
    );
    assert!(!g.is_session_detached(&sid));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "exactly one body");
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        0,
        "queue drained into the rebuilt session"
    );
    let submitted: Vec<String> = fake
        .submissions
        .lock()
        .await
        .iter()
        .map(|(_, text)| text.clone())
        .collect();
    assert_eq!(
        submitted,
        vec![
            "hello after restart".to_string(),
            "second message".to_string()
        ]
    );
    assert_eq!(
        patele_harness::execution::session_body::probe(&project_dir, &sid),
        patele_harness::execution::session_body::BodyProbe::Absent,
        "the old record is gone; the new body's record is the fake's business"
    );
}

/// `/stop` / `agent_stop` / project stop on a detached sid ENDS the body
/// (the one case the daemon signals such a process — on the user's word)
/// and forgets it; the sid is then a plain stopped session.
#[tokio::test]
async fn explicit_stop_ends_a_detached_body() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let sid;
    {
        let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
        let mut gateway = Gateway::new(fake, "alpha", &project_dir);
        gateway.enable_persistence(tmp.path()).unwrap();
        sid = spawn_managed(&mut gateway).await;
    }
    let mut child = plant_body(&project_dir, &sid);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut restarted = Gateway::new(fake.clone(), "alpha", &project_dir);
    restarted.enable_persistence(tmp.path()).unwrap();
    restarted.reconcile_restored_sessions().await;
    assert!(restarted.is_session_detached(&sid));
    let pid = child.id();

    restarted.stop_session_detached(&sid).await.unwrap();
    assert!(!restarted.is_session_detached(&sid));
    assert!(!restarted.is_session_live(&sid));
    // The process is gone (reap it so the assertion is about the kill,
    // not a zombie).
    let status = child.wait().expect("stopped body is waitable");
    assert!(
        !status.success() || status.code().is_none(),
        "signalled: {status:?}"
    );
    assert!(!patele_harness::execution::session_body::body_is_alive(
        &patele_harness::execution::session_body::SessionBody {
            pid,
            fingerprint: String::new(),
            adapter: String::new(),
            recorded_at: String::new(),
        },
        &sid
    ));
    assert_eq!(
        patele_harness::execution::session_body::probe(&project_dir, &sid),
        patele_harness::execution::session_body::BodyProbe::Absent
    );
    // A later turn cold-resumes the sid like any stopped session (a fresh
    // body, no queue).
    let id = restarted
        .submit_to_sid(&sid, "after stop".into())
        .await
        .unwrap();
    assert!(!id.starts_with("queued-behind-body:"), "got {id}");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
}

/// A body that never exits on its own (real `pi` after stdin EOF stays
/// alive while a background task it started runs) must not hold its sid
/// hostage: `/interrupt` ends that PROCESS and the SAME sid comes back on
/// its context — not stopped, the chat's focus kept, the turns queued
/// behind the body delivered (docs-local issue #211).
#[tokio::test]
async fn interrupt_ends_a_detached_body_and_resumes_the_same_sid() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let sid;
    {
        let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
        let mut gateway = Gateway::new(fake, "alpha", &project_dir);
        gateway.enable_persistence(tmp.path()).unwrap();
        sid = spawn_managed(&mut gateway).await;
        gateway.current_session.set(&chat, sid.clone());
        gateway.persist_routing().unwrap();
    }
    let mut child = plant_body(&project_dir, &sid);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut restarted = Gateway::new(fake.clone(), "alpha", &project_dir);
    restarted.enable_persistence(tmp.path()).unwrap();
    restarted.reconcile_restored_sessions().await;
    assert!(restarted.is_session_detached(&sid));
    let replies = restarted
        .submit_to_current(&chat, "", "hello after restart".into())
        .await
        .unwrap();
    assert!(
        replies
            .iter()
            .any(|r| r.contains(&format!("/interrupt {sid}"))),
        "the receipt names the way out that keeps the session: {replies:?}"
    );

    let replies = restarted
        .handle_text("web", "web-api", "web-api", "/interrupt")
        .await
        .unwrap();
    assert!(
        replies.iter().any(|r| r.contains("正在结束")),
        "the bare /interrupt reached the detached focus: {replies:?}"
    );
    // The kill runs on its own task, off the gateway lock: yield to it.
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "body not ended"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert!(status.code().is_none(), "signalled: {status:?}");

    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    // The watcher waits for the kill task's hand-over before it rebuilds.
    let started = std::time::Instant::now();
    while !gateway.lock().await.is_session_live(&sid) {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "rebuilt once the kill handed over"
        );
        Gateway::body_watch_tick(&gateway).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let g = gateway.lock().await;
    assert!(g.is_session_live(&sid), "the same sid is live again");
    assert!(!g.is_session_detached(&sid));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "exactly one body");
    assert_eq!(g.current_session.get(&chat), Some(sid.clone()));
    assert!(
        read_session_meta(&project_dir, &sid)
            .unwrap()
            .stopped_at
            .is_none(),
        "an interrupt is not a stop"
    );
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        0
    );
    let submitted: Vec<String> = fake
        .submissions
        .lock()
        .await
        .iter()
        .map(|(_, text)| text.clone())
        .collect();
    assert_eq!(submitted, vec!["hello after restart".to_string()]);
}

/// Issue #210 follow-up: the post-mortem batch is taken off the gateway in
/// one go, so one panicking post-mortem must not drop the others.
#[tokio::test]
async fn body_watch_tick_runs_every_post_mortem_when_one_panics() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", &project_dir);
    gateway.enable_persistence(tmp.path()).unwrap();
    let first = spawn_managed(&mut gateway).await;
    let second = spawn_managed(&mut gateway).await;
    fake.panic_recover_for.lock().unwrap().insert(first.clone());
    let body = patele_harness::execution::session_body::SessionBody {
        pid: 1,
        fingerprint: String::new(),
        adapter: String::new(),
        recorded_at: String::new(),
    };
    for sid in [&first, &second] {
        gateway.post_mortem_pending.push((
            sid.clone(),
            "alpha".into(),
            project_dir.clone(),
            body.clone(),
        ));
    }
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    Gateway::body_watch_tick(&gateway).await;
    assert_eq!(
        *fake.recovered_for.lock().unwrap(),
        vec![first, second],
        "the post-mortem after the panicking one still ran"
    );
}

/// Restart a gateway over `tmp` with `sid`'s body still running and the
/// chat focused on it: the shape every detached-body wait test starts from.
async fn restarted_with_live_body(
    tmp: &std::path::Path,
    project_dir: &std::path::Path,
    chat: &ChatKey,
) -> (String, std::process::Child, Arc<FakeAdapter>, Gateway) {
    let sid;
    {
        let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
        let mut gateway = Gateway::new(fake, "alpha", project_dir);
        gateway.enable_persistence(tmp).unwrap();
        sid = spawn_managed(&mut gateway).await;
        gateway.current_session.set(chat, sid.clone());
        gateway.persist_routing().unwrap();
    }
    let child = plant_body(project_dir, &sid);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut restarted = Gateway::new(fake.clone(), "alpha", project_dir);
    restarted.enable_persistence(tmp).unwrap();
    restarted.reconcile_restored_sessions().await;
    assert!(restarted.is_session_detached(&sid));
    (sid, child, fake, restarted)
}

fn set_activity(fake: &FakeAdapter, turn_ended: bool, quiet_secs: u64) {
    *fake.detached_activity.lock().unwrap() = Some(patele_harness::DetachedActivity {
        turn_ended,
        quiet_for: std::time::Duration::from_secs(quiet_secs),
    });
}

/// The wait behind a body from before a restart is bounded without anyone
/// knowing `/interrupt` (docs-local issue #211): once a turn is queued and
/// the body's record says its last turn ended and it has gone quiet, the
/// watcher ends that PROCESS and the SAME sid resumes on its context with
/// the queued turn. Until then — nobody waiting, a turn still open, or not
/// quiet long enough — the body is left alone.
#[tokio::test]
async fn a_queued_turn_ends_an_idle_detached_body_and_resumes_the_same_sid() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, fake, restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));

    // Idle, but nobody is waiting on it: its background work runs on.
    set_activity(&fake, true, 600);
    Gateway::body_watch_tick(&gateway).await;
    assert!(gateway.lock().await.is_session_detached(&sid));

    let id = gateway
        .lock()
        .await
        .submit_to_sid(&sid, "hello after restart".into())
        .await
        .unwrap();
    assert!(id.starts_with("queued-behind-body:"), "got {id}");
    // A turn still open, or an ended one not quiet long enough: wait.
    set_activity(&fake, false, 600);
    Gateway::body_watch_tick(&gateway).await;
    set_activity(&fake, true, 5);
    Gateway::body_watch_tick(&gateway).await;
    assert!(gateway.lock().await.is_session_detached(&sid));
    assert_eq!(child.try_wait().unwrap(), None, "the body is untouched");

    set_activity(&fake, true, 60);
    Gateway::body_watch_tick(&gateway).await;
    let status = child.wait().unwrap();
    assert!(status.code().is_none(), "signalled: {status:?}");
    let g = gateway.lock().await;
    assert!(g.is_session_live(&sid), "the same sid is live again");
    assert!(!g.is_session_detached(&sid));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "exactly one body");
    assert_eq!(g.current_session.get(&chat), Some(sid.clone()));
    assert!(read_session_meta(&project_dir, &sid)
        .unwrap()
        .stopped_at
        .is_none());
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        0
    );
    let submitted: Vec<String> = fake
        .submissions
        .lock()
        .await
        .iter()
        .map(|(_, text)| text.clone())
        .collect();
    assert_eq!(submitted, vec!["hello after restart".to_string()]);
}

/// A body that is still mid-turn keeps the wait — but not forever: a turn
/// whose record has been silent past the stall bound is treated as idle.
#[tokio::test]
async fn a_queued_turn_ends_a_stalled_detached_body() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    restarted
        .submit_to_sid(&sid, "are you there".into())
        .await
        .unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    set_activity(&fake, false, 29 * 60);
    Gateway::body_watch_tick(&gateway).await;
    assert!(gateway.lock().await.is_session_detached(&sid));

    set_activity(&fake, false, 31 * 60);
    Gateway::body_watch_tick(&gateway).await;
    child.wait().unwrap();
    let g = gateway.lock().await;
    assert!(g.is_session_live(&sid));
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        0
    );
}

fn progress_paths(tmp: &std::path::Path) -> patele_core::PatelePaths {
    patele_core::PatelePaths {
        root: tmp.join("home"),
        projects_root: tmp.join("projects"),
    }
}

/// Poll the project's progress ledger until a line matches `needle`.
async fn ledger_has(paths: &patele_core::PatelePaths, needle: &str) -> bool {
    for _ in 0..100 {
        let body = std::fs::read_to_string(paths.progress_jsonl("alpha")).unwrap_or_default();
        if body.lines().any(|l| l.contains(needle)) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

fn submitted_texts(fake: &FakeAdapter) -> Vec<String> {
    fake.submissions
        .try_lock()
        .unwrap()
        .iter()
        .map(|(_, text)| text.clone())
        .collect()
}

/// The automatic path records itself honestly: the ledger says the
/// process was ended for a waiting turn (`ended_idle`), not that it
/// exited on its own.
#[tokio::test]
async fn an_auto_ended_body_is_recorded_as_such() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    let paths = progress_paths(tmp.path());
    restarted.enable_project_creation(paths.clone());
    restarted.submit_to_sid(&sid, "hi".into()).await.unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    set_activity(&fake, true, 60);
    Gateway::body_watch_tick(&gateway).await;
    child.wait().unwrap();
    assert!(
        ledger_has(&paths, r#""reason":"ended_idle""#).await,
        "the exit is recorded under ended_idle"
    );
    let ledger = std::fs::read_to_string(paths.progress_jsonl("alpha")).unwrap();
    assert!(
        !ledger
            .lines()
            .any(|l| l.contains("session_body_exited") && l.contains(r#""reason":"exited""#)),
        "not recorded as a natural exit: {ledger}"
    );
    assert!(gateway.lock().await.is_session_live(&sid));
}

/// Ending a body for a waiting turn never signals what it started: the
/// background child keeps running, and the user and the ledger are told
/// exactly which processes were left running unattended (checker A).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_ended_body_reports_the_background_processes_it_left_running() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut planted, fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    // Swap the planted body for one that started a background process.
    body_gone(&mut planted);
    let pidfile = tmp.path().join("bg.pid");
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("sleep 62 & echo $! > {}; wait", pidfile.display()))
        .env(patele_harness::execution::session_body::BODY_SID_ENV, &sid)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    patele_harness::execution::session_body::record(&project_dir, &sid, Some(child.id()), "test")
        .unwrap();
    let bg = loop {
        if let Some(pid) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            break pid;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    restarted.detached.get_mut(&sid).unwrap().body =
        patele_harness::execution::session_body::read(&project_dir, &sid).unwrap();
    let paths = progress_paths(tmp.path());
    restarted.enable_project_creation(paths.clone());
    let mut events = restarted.subscribe_events();
    restarted.submit_to_sid(&sid, "hi".into()).await.unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    set_activity(&fake, true, 60);
    Gateway::body_watch_tick(&gateway).await;
    child.wait().unwrap();

    assert!(
        patele_harness::execution::session_body::process_exists(bg),
        "the background process is never signalled"
    );
    let mut told = false;
    while let Ok(event) = events.try_recv() {
        if event.content.contains("still running, unattended")
            && event.content.contains(&format!("pid {bg} `sleep 62`"))
        {
            told = true;
        }
    }
    assert!(told, "the reply target is told what is still running");
    assert!(ledger_has(&paths, r#""orphans":[{"cmd":"sleep 62","fingerprint":""#).await);
    assert!(ledger_has(&paths, &format!(r#""pid":{bg}}}]"#)).await);
    assert!(gateway.lock().await.is_session_live(&sid));
    unsafe {
        libc::kill(bg as i32, libc::SIGKILL);
    }
}

/// The watcher decides off the lock, so it can reach a body a user's
/// `/stop` (or `/interrupt`) already marked. It must never relabel that
/// end: a stop it overwrote would be undone by the watcher's rebuild
/// (checker D1). Only a stop may take over an interrupt.
#[tokio::test]
async fn the_watcher_never_relabels_a_users_stop_or_interrupt() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    restarted.submit_to_sid(&sid, "hi".into()).await.unwrap();
    // A /stop is in flight: it marked the body and is ending it.
    restarted.detached.get_mut(&sid).unwrap().ending = Some("stopping");
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    set_activity(&fake, true, 600);
    Gateway::body_watch_tick(&gateway).await;
    assert_eq!(
        child.try_wait().unwrap(),
        None,
        "the watcher did not end it"
    );
    {
        let g = gateway.lock().await;
        assert_eq!(g.detached.get(&sid).unwrap().ending, Some("stopping"));
        assert!(
            !g.is_session_live(&sid),
            "nothing was rebuilt over the stop"
        );
    }
    assert!(
        !Gateway::end_detached_body_shared(&gateway, &sid, "ended_idle")
            .await
            .unwrap()
    );
    // The body dies (the stop's kill): still the stop's to finish.
    body_gone(&mut child);
    Gateway::body_watch_tick(&gateway).await;
    assert!(gateway.lock().await.is_session_detached(&sid));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "no rebuild");

    // An interrupt in flight is not relabelled by the automatic path...
    gateway.lock().await.detached.get_mut(&sid).unwrap().ending = Some("interrupted");
    assert!(
        !Gateway::end_detached_body_shared(&gateway, &sid, "ended_idle")
            .await
            .unwrap()
    );
    assert_eq!(
        gateway.lock().await.detached.get(&sid).unwrap().ending,
        Some("interrupted")
    );
    // ...but a stop may take it over.
    assert!(
        Gateway::end_detached_body_shared(&gateway, &sid, "stopping")
            .await
            .unwrap()
    );
}

/// An interrupt whose kill fails must not leave its mark behind: the next
/// `/interrupt` really ends the body instead of replying "正在结束" and
/// doing nothing (checker D2).
#[tokio::test]
async fn a_failed_interrupt_lifts_its_mark() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, _fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    let pid = child.id();
    FAIL_BODY_END_PIDS.lock().unwrap().push(pid);
    assert!(restarted.end_detached_body(&sid));
    // Let the kill task run and fail.
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        if matches!(
            restarted.body_ends.lock().unwrap().get(&sid),
            Some(BodyEnd::Failed)
        ) {
            break;
        }
    }
    FAIL_BODY_END_PIDS.lock().unwrap().retain(|p| *p != pid);
    assert_eq!(
        child.try_wait().unwrap(),
        None,
        "the failed kill left it alive"
    );

    assert!(
        restarted.end_detached_body(&sid),
        "a second interrupt is taken"
    );
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the second interrupt must really end the body"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert!(status.code().is_none(), "signalled: {status:?}");
}

/// A body can be seen dead while the kill that ended it has not handed
/// over yet: the report waits for the hand-over instead of going out
/// without the orphans, and an orphan whose pid now belongs to another
/// process (start time changed) is never named (checker N1).
#[tokio::test]
async fn the_report_waits_for_the_kill_and_names_only_its_own_orphans() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    let mut events = restarted.subscribe_events();
    restarted.submit_to_sid(&sid, "hi".into()).await.unwrap();
    restarted.detached.get_mut(&sid).unwrap().ending = Some("interrupted");
    Gateway::start_body_end(&restarted.body_ends, &sid);
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    // The kill took the body, but has not handed over.
    body_gone(&mut child);
    Gateway::body_watch_tick(&gateway).await;
    assert!(gateway.lock().await.is_session_detached(&sid), "deferred");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);

    // Hand-over: one orphan whose pid is now somebody else (this test
    // process, with a start time that does not match).
    let reused = std::process::id();
    Gateway::set_body_end(
        &gateway.lock().await.body_ends,
        &sid,
        BodyEnd::Ended(vec![patele_harness::execution::session_body::Orphan {
            pid: reused,
            cmd: "npm run dev".to_string(),
            fingerprint: "0".to_string(),
        }]),
    );
    Gateway::body_watch_tick(&gateway).await;
    assert!(gateway.lock().await.is_session_live(&sid));
    while let Ok(event) = events.try_recv() {
        assert!(
            !event.content.contains("still running, unattended"),
            "a reused pid is not reported: {}",
            event.content
        );
    }
    assert!(gateway.lock().await.body_ends.lock().unwrap().is_empty());
}

/// A caller that goes away mid-kill (a web client disconnecting drops the
/// REST future) must not strand the sid: the kill and its hand-over run
/// on their own task, the watcher still resumes the session and delivers
/// its queue (checker C1). A hand-over that never comes ages out.
#[tokio::test]
async fn a_dropped_interrupt_caller_does_not_strand_the_session() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    restarted.submit_to_sid(&sid, "hi".into()).await.unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    let pid = child.id();
    SLOW_BODY_END_PIDS.lock().unwrap().push(pid);
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        Gateway::interrupt_session_shared(&gateway, &sid),
    )
    .await;
    assert!(dropped.is_err(), "the caller went away mid-kill");
    let started = std::time::Instant::now();
    while !gateway.lock().await.is_session_live(&sid) {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the session must come back without its caller"
        );
        let _ = child.try_wait();
        Gateway::body_watch_tick(&gateway).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    SLOW_BODY_END_PIDS.lock().unwrap().retain(|p| *p != pid);
    assert_eq!(submitted_texts(&fake), vec!["hi"]);

    // A hand-over that never comes is settled as a failed end.
    let mut g = gateway.lock().await;
    g.detached.insert(
        "s99".into(),
        DetachedBody {
            sid: "s99".into(),
            slug: "alpha".into(),
            cwd: project_dir.clone(),
            body: patele_harness::execution::session_body::SessionBody {
                pid: 0,
                fingerprint: String::new(),
                adapter: "fake".into(),
                recorded_at: String::new(),
            },
            since: chrono::Utc::now(),
            reason: "daemon_restart",
            ending: Some("interrupted"),
        },
    );
    Gateway::set_body_end(
        &g.body_ends,
        "s99",
        BodyEnd::InProgress {
            token: 0,
            since: Instant::now()
                .checked_sub(Gateway::BODY_END_STALE)
                .expect("a monotonic clock older than 30s"),
        },
    );
    g.settle_body_ends();
    assert_eq!(g.detached.get("s99").unwrap().ending, None);
    assert!(g.body_ends.lock().unwrap().get("s99").is_none());
}

/// End to end: a delegated task queued behind a body whose session then
/// fails to come back is withdrawn, its PARENT — a real session — receives
/// the "withdrawn, did not run, send it again" turn through the ordinary
/// completion path, the request is no longer outstanding, and a restart's
/// reconcile does not tell the parent a second time (checker item 4).
#[tokio::test]
async fn a_withdrawn_task_answers_its_parent_once_through_the_completion_path() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (child, mut body, fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    let parent = spawn_managed(&mut restarted).await;
    let request_id = restarted
        .accept_delegation_request(
            &DelegationStoreClaim::for_test(&child),
            &parent,
            patele_harness::NotifyMode::Final,
            Some("build the thing".into()),
            TurnRouting::Queue,
            None,
        )
        .expect("accepted");
    crate::pending_turns::enqueue_pending_turn(
        &project_dir,
        &child,
        "build the thing",
        Some("mcp".into()),
        false,
        TurnIntent::from_origin(TurnOrigin::Internal).pending(),
        Some(request_id.clone()),
    )
    .unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    fake.fail_starts.store(1, Ordering::SeqCst);
    Gateway::interrupt_session_shared(&gateway, &child)
        .await
        .unwrap();
    body.wait().unwrap();
    Gateway::body_watch_tick(&gateway).await;

    let told: Vec<String> = submitted_texts(&fake)
        .into_iter()
        .filter(|text| text.contains("withdrawn and did not run"))
        .collect();
    assert_eq!(told.len(), 1, "the parent is told once: {told:?}");
    assert!(told[0].contains(&request_id), "{}", told[0]);
    {
        let g = gateway.lock().await;
        assert!(
            g.outstanding_request_ids(&child, &parent).is_empty(),
            "the request is settled"
        );
        assert!(g
            .delegation_request_state(&child, &request_id)
            .is_some_and(|state| state.is_terminal()));
    }
    assert!(!submitted_texts(&fake)
        .iter()
        .any(|t| t == "build the thing"));

    // A restart reconciles the store and tells the parent nothing new.
    let fake2 = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut again = Gateway::new(fake2.clone(), "alpha", &project_dir);
    again.enable_persistence(tmp.path()).unwrap();
    let again = Arc::new(tokio::sync::Mutex::new(again));
    Gateway::reconcile_delegations(Arc::clone(&again)).await;
    assert!(
        !submitted_texts(&fake2)
            .iter()
            .any(|text| text.contains("withdrawn")),
        "no second notification after a restart"
    );
    assert!(again
        .lock()
        .await
        .outstanding_request_ids(&child, &parent)
        .is_empty());
}

/// A REST `/stop` whose client goes away mid-kill still finishes the
/// stop: the session ends up stopped, not detached with a `stopping` mark
/// nobody will ever lift (checker item a).
#[tokio::test]
async fn a_dropped_stop_caller_still_stops_the_session() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, _fake, restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    let pid = child.id();
    SLOW_BODY_END_PIDS.lock().unwrap().push(pid);
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        Gateway::stop_session_shared(&gateway, &sid),
    )
    .await;
    assert!(dropped.is_err(), "the caller went away mid-stop");
    let started = std::time::Instant::now();
    loop {
        let _ = child.try_wait();
        let stopped = read_session_meta(&project_dir, &sid)
            .unwrap()
            .stopped_at
            .is_some();
        if stopped && !gateway.lock().await.is_session_detached(&sid) {
            break;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the stop must finish without its caller"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    SLOW_BODY_END_PIDS.lock().unwrap().retain(|p| *p != pid);
}

/// When the session does not come back after its old process ended, the
/// people promised a resume are told why, the queued turns are kept, and
/// the next message delivers them FIRST, in order — never ahead of them,
/// never stranded (checker finding B, docs-local issue #211).
#[tokio::test]
async fn a_failed_rebuild_reports_and_the_queue_goes_out_first_on_the_next_message() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let chat = web_api_chat();
    let (sid, mut child, fake, mut restarted) =
        restarted_with_live_body(tmp.path(), &project_dir, &chat).await;
    let paths = progress_paths(tmp.path());
    restarted.enable_project_creation(paths.clone());
    let mut events = restarted.subscribe_events();
    restarted.submit_to_sid(&sid, "Q1".into()).await.unwrap();
    // A parent's delegated task, queued behind the same body: withdrawn
    // when the parent is told the resume failed, so it never runs late.
    crate::pending_turns::enqueue_pending_turn(
        &project_dir,
        &sid,
        "TASK",
        Some("mcp".into()),
        false,
        TurnIntent::from_origin(TurnOrigin::Internal).pending(),
        Some("req-7".into()),
    )
    .unwrap();
    restarted.submit_to_sid(&sid, "Q2".into()).await.unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));

    fake.fail_starts.store(1, Ordering::SeqCst);
    Gateway::interrupt_session_shared(&gateway, &sid)
        .await
        .expect("the REST door ends the body off the lock");
    child.wait().unwrap();
    Gateway::body_watch_tick(&gateway).await;
    assert!(!gateway.lock().await.is_session_live(&sid));
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        2,
        "the human lines are kept; the delegated task is withdrawn"
    );
    let mut told = false;
    while let Ok(event) = events.try_recv() {
        if event.content.contains("could not be resumed")
            && event.content.contains("2 queued message(s) are kept")
        {
            told = true;
        }
    }
    assert!(
        told,
        "the reply target hears why the session did not come back"
    );
    // The parent side is covered end to end by
    // `a_withdrawn_task_answers_its_parent_once_through_the_completion_path`.
    assert!(ledger_has(&paths, r#""reason":"interrupted""#).await);

    let id = gateway
        .lock()
        .await
        .submit_to_sid(&sid, "M3".into())
        .await
        .unwrap();
    assert!(!id.starts_with("queued-behind-body:"), "got {id}");
    assert_eq!(submitted_texts(&fake), vec!["Q1", "Q2", "M3"]);
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        0
    );
}

/// A message enqueued for a dead in-map child whose resume then fails is
/// taken back: the error says it was NOT delivered (so sending it again
/// is safe) and names `/new`, and resending delivers it exactly once
/// (checker finding D).
#[tokio::test]
async fn a_failed_resume_takes_the_undelivered_message_back() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", &project_dir);
    gateway.enable_persistence(tmp.path()).unwrap();
    let sid = spawn_managed(&mut gateway).await;
    fake.live.store(false, Ordering::SeqCst);
    fake.fail_starts.store(1, Ordering::SeqCst);

    let err = gateway
        .submit_to_sid(&sid, "hello".into())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("was not delivered"), "{err}");
    assert!(err.contains("`/new`"), "{err}");
    assert_eq!(
        crate::pending_turns::pending_turn_count(&project_dir, &sid),
        0,
        "the undelivered line is not left to go out later"
    );
    gateway.submit_to_sid(&sid, "hello".into()).await.unwrap();
    assert_eq!(submitted_texts(&fake), vec!["hello"]);
}

/// A body record whose process is already GONE at restore time means the
/// body finished (or died) while no daemon was watching. The session is
/// rebuilt at once; the watcher's post-mortem then reports the unanswered
/// prompt honestly (the fake vendor keeps no recoverable record): an
/// `unobserved` row in the mirror, an Answer to the reply target, and a
/// boundary signal so a delegation parent does not keep waiting.
#[tokio::test]
async fn stale_body_record_reports_the_unobserved_turn() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let sid;
    {
        let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
        let mut gateway = Gateway::new(fake, "alpha", &project_dir);
        gateway.enable_persistence(tmp.path()).unwrap();
        sid = spawn_managed(&mut gateway).await;
    }
    // The prompt patele delivered but never saw answered.
    patele_harness::execution::turns_mirror::append_turn(
        &project_dir,
        &sid,
        &patele_harness::execution::turns_mirror::TurnRecord {
            exec_turn_id: None,
            turn_id: "t-open".into(),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: "finish the task".into(),
            assistant: String::new(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();
    // A body that already exited unobserved.
    let mut child = plant_body(&project_dir, &sid);
    body_gone(&mut child);

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut restarted = Gateway::new(fake.clone(), "alpha", &project_dir);
    restarted.enable_persistence(tmp.path()).unwrap();
    let (dtx, mut drx) = tokio::sync::mpsc::unbounded_channel();
    restarted.set_delegation_notifier_tx(dtx);
    let mut events = restarted.subscribe_events();
    restarted.reconcile_restored_sessions().await;
    assert!(
        !restarted.is_session_detached(&sid),
        "the body record was stale: nothing to wait for"
    );
    assert!(
        !restarted.is_session_live(&sid),
        "boot spawns nothing — recovering the unobserved turn does not need a live thread"
    );
    assert_eq!(restarted.post_mortem_pending.len(), 1);

    let gateway = Arc::new(tokio::sync::Mutex::new(restarted));
    Gateway::body_watch_tick(&gateway).await;
    assert!(gateway.lock().await.post_mortem_pending.is_empty());

    let turns =
        patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &sid).unwrap();
    let last = turns.last().expect("a post-mortem row");
    assert_eq!(last.outcome.as_deref(), Some("unobserved"));
    assert_eq!(last.error_kind.as_deref(), Some("body_unobserved"));

    let answer = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let ev = events.recv().await.expect("broadcast open");
            if matches!(ev.kind, GatewayEventKind::Answer) && ev.sid.as_deref() == Some(&sid) {
                return ev;
            }
        }
    })
    .await
    .expect("the reply target is told");
    assert!(
        answer.content.contains("could not be recovered"),
        "{}",
        answer.content
    );

    let crate::delegation::DelegationPulse::Signal(signal) = drx
        .try_recv()
        .expect("boundary signal for the delegation notifier")
    else {
        panic!("a recovered turn publishes a boundary signal, not a turn-open pulse");
    };
    assert_eq!(signal.child_sid, sid);
    assert!(signal.boundary);
    assert!(
        signal.vendor_error,
        "an unanswered task is reported as not-ok"
    );
}

/// Seed a `.claude/agents/<role>.md` under `project_dir` so the `/role`
/// existence check (`patele_core::read_role`) resolves it. Minimal frontmatter
/// is enough; the gateway only checks the file exists, not its contents.
fn seed_role(project_dir: &std::path::Path, role: &str) {
    seed_role_with_model(project_dir, role, None);
}

fn seed_role_with_model(project_dir: &std::path::Path, role: &str, model: Option<&str>) {
    let agents = project_dir.join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let model = model.map(|m| format!("model: {m}\n")).unwrap_or_default();
    std::fs::write(
        agents.join(format!("{role}.md")),
        format!("---\nname: {role}\n{model}---\n{role} role.\n"),
    )
    .unwrap();
}

/// Poll a [`Gateway::subscribe_events`] receiver for the next `Answer`
/// event, skipping any `Reaction`/`Progress` noise in between. Bounded so
/// a real regression (the pump never sends) fails the test instead of
/// hanging.
async fn recv_answer(events: &mut tokio::sync::broadcast::Receiver<GatewayEvent>) -> GatewayEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let ev = events.recv().await.expect("broadcast tee still open");
            if matches!(ev.kind, GatewayEventKind::Answer) {
                return ev;
            }
        }
    })
    .await
    .expect("an Answer event arrives")
}

async fn recv_sink_answers(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<GatewayEvent>,
    count: usize,
) -> Vec<GatewayEvent> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut answers = Vec::new();
        while answers.len() < count {
            let event = events.recv().await.expect("gateway sink remains open");
            if matches!(event.kind, GatewayEventKind::Answer) {
                answers.push(event);
            }
        }
        answers
    })
    .await
    .expect("expected Answer events arrive")
}

async fn wait_for_turn_idle(gateway: &Gateway, sid: &str) {
    for _ in 0..100 {
        if !gateway.session_turn_in_flight(sid) {
            tokio::task::yield_now().await;
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("turn {sid} did not reach its boundary");
}

/// Register `slug` in the catalog with a persisted `ProjectState.owner`.
/// Ownership is what a tenant's visibility is computed from, so any fixture
/// that drives a NON-operator chat has to say which project it owns —
/// otherwise the principal correctly resolves to "no project" and cannot
/// spawn (`current_project_for`).
fn seed_owned_project(paths: &patele_core::PatelePaths, slug: &str, owner: Option<&str>) {
    let dir = paths.projects_root.join(slug);
    std::fs::create_dir_all(dir.join(".patele")).unwrap();
    let mut state = patele_core::ProjectState::initial(slug.to_string());
    state.owner = owner.map(str::to_string);
    state
        .save(&patele_core::PatelePaths::project_state_in(&dir))
        .unwrap();
    patele_core::config::upsert_project(
        &paths.root,
        patele_core::ProjectEntry {
            slug: slug.to_string(),
            path: dir,
            host: patele_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".to_string(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();
}

fn mirror_test_paths(tmp: &tempfile::TempDir) -> (PatelePaths, PathBuf) {
    let paths = PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let project_dir = paths.projects_root.join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    (paths, project_dir)
}

fn seed_global_telegram(paths: &PatelePaths, allowed_chat_ids: Vec<String>) {
    crate::credentials::save(
        &paths.im_credentials_path(),
        &crate::credentials::Credentials {
            telegram: Some(crate::credentials::TelegramCreds {
                bot_token: "123:test".into(),
                allowed_chat_ids,
                require_mention: false,
            }),
        },
    )
    .unwrap();
}

/// Fetch a `/sessions` or `/projects` list as the user SEES it, regardless
/// of whether it arrives as a plain-text inline reply (mock / web / chat)
/// or — on a button-capable channel (Telegram) — as an event carrying the
/// list text + inline switch buttons. Returns the list text as a
/// single-element Vec so ACL assertions read identically across channels.
async fn list_text(
    gateway: &mut Gateway,
    events: &mut tokio::sync::broadcast::Receiver<GatewayEvent>,
    channel: &str,
    chat_id: &str,
    user_id: &str,
    cmd: &str,
) -> Vec<String> {
    let replies = gateway
        .handle_text(channel, chat_id, user_id, cmd)
        .await
        .unwrap();
    if replies.is_empty() {
        // Button-capable channel → the list rode the event sink.
        vec![recv_answer(events).await.content]
    } else {
        replies
    }
}

/// Regression: a real `legacy harness app-server` turn emits the agent message
/// as a streaming `ItemUpdated` delta AND a final `ItemCompleted`
/// carrying the full text (verified live: delta "391" + completed
/// "391"). The chat pump (`event_text`) must forward ONLY the final —
/// else every legacy harness reply is doubled. Pi's reply arrives solely as
/// `ItemCompleted{AgentMessage}` (its `ItemUpdated` is `Reasoning`), so the
/// streaming-delta drop is a no-op for Pi.
#[test]
fn event_text_forwards_final_not_codex_streaming_delta() {
    // The streaming delta must NOT become a chat message.
    assert_eq!(
        event_text(&agent_msg(|item| ThreadEvent::ItemUpdated { item }, "391")),
        None,
        "codex streaming ItemUpdated delta must be suppressed"
    );
    // The final completed message is the one reply.
    assert_eq!(
        event_text(&agent_msg(
            |item| ThreadEvent::ItemCompleted { item },
            "391"
        )),
        Some("391".to_string()),
    );
    // The empty placeholder `item/completed` legacy harness emits first is not a
    // reply.
    assert_eq!(
        event_text(&agent_msg(|item| ThreadEvent::ItemCompleted { item }, "")),
        None,
    );
    // Pi's reasoning rides ItemUpdated too — also dropped (no chat
    // noise), confirming the fix doesn't leak thinking into chat.
    let reasoning = ThreadEvent::ItemUpdated {
        item: ThreadItem {
            id: "r".into(),
            details: ThreadItemDetails::Reasoning("thinking".into()),
        },
    };
    assert_eq!(event_text(&reasoning), None);
}

// ----- fix #2: GatewayEvent broadcast tee (per-session SSE source) -----

fn fake_event(sid: Option<&str>) -> GatewayEvent {
    GatewayEvent {
        interim: false,
        id: "e1".into(),
        channel: "web".into(),
        chat_id: "web-api".into(),
        thread_ts: None,
        content: "hi".into(),
        kind: GatewayEventKind::Answer,
        attachments: Vec::new(),
        options: Vec::new(),
        status: None,
        sid: sid.map(str::to_string),
        slug: None,
    }
}

/// The sink tees one event to BOTH the mpsc delivery path (IM/web) and the
/// broadcast fan-out (per-session SSE) — neither leg is skipped.
#[tokio::test]
async fn gateway_event_sink_tees_to_mpsc_and_broadcast() {
    let (mtx, mut mrx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    let (btx, mut brx) = tokio::sync::broadcast::channel::<GatewayEvent>(8);
    let sink = GatewayEventSink {
        mpsc: mtx,
        broadcast: btx,
        closing: Arc::default(),
    };
    assert!(sink.send(fake_event(Some("s1"))), "mpsc live ⇒ send ok");
    assert_eq!(mrx.recv().await.unwrap().sid.as_deref(), Some("s1"));
    assert_eq!(brx.recv().await.unwrap().sid.as_deref(), Some("s1"));
}

/// A broadcast send with no live SSE subscriber must NOT stop delivery: the
/// mpsc leg still carries the event and `send` stays true.
#[tokio::test]
async fn gateway_event_sink_send_ok_with_no_subscriber() {
    let (mtx, mut mrx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    let (btx, _) = tokio::sync::broadcast::channel::<GatewayEvent>(8);
    let sink = GatewayEventSink {
        mpsc: mtx,
        broadcast: btx,
        closing: Arc::default(),
    };
    assert!(sink.send(fake_event(None)), "no SSE subscriber ⇒ still ok");
    assert!(mrx.recv().await.is_some());
}

/// The log lines `f` emits on this thread, as `LEVEL message` text.
fn captured_logs(f: impl FnOnce()) -> String {
    #[derive(Clone, Default)]
    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Buf::default();
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let bytes = buf.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

/// Issue #210: a closed delivery sink outside shutdown is an outage and
/// says so at ERROR, for every send shape; once the daemon has raised
/// the closing flag the same stop is quiet (no ERROR on a clean stop).
#[test]
fn closed_sink_logs_error_only_outside_shutdown() {
    let (mtx, mrx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    drop(mrx);
    let (btx, _) = tokio::sync::broadcast::channel::<GatewayEvent>(8);
    let sink = GatewayEventSink {
        mpsc: mtx,
        broadcast: btx,
        closing: Arc::default(),
    };
    let send_all = || {
        assert!(!sink.send(fake_event(Some("s7"))));
        assert!(!sink.send_delivery_only(fake_event(Some("s7"))));
        assert!(!sink.send_broadcast_only(fake_event(Some("s7"))));
    };

    let outage = captured_logs(send_all);
    assert_eq!(
        outage.matches("ERROR").count(),
        3,
        "every send shape reports the outage: {outage}"
    );
    assert!(outage.contains("s7"), "the log names the session: {outage}");

    sink.closing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let shutdown = captured_logs(send_all);
    assert!(
        !shutdown.contains("ERROR"),
        "clean stop is quiet: {shutdown}"
    );
    assert!(shutdown.contains("DEBUG"), "{shutdown}");
}

/// `subscribe_events` hands out a live receiver off the gateway's held
/// broadcast, so an event published through the tee reaches an SSE
/// subscriber. (The per-session SSE handler then filters by `sid`.)
#[tokio::test]
async fn subscribe_events_receives_emitted_event() {
    let adapter: Arc<dyn HarnessAdapter + Send + Sync> = Arc::new(FakeAdapter::default());
    let mut gw = Gateway::new(adapter, "demo", std::env::temp_dir());
    let mut sub = gw.subscribe_events();
    // Wire a delivery sink (production path); set_event_sink reuses the
    // gateway's held broadcast, so `sub` sees what the tee publishes.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(tx);
    let sink = gw.event_sink.clone().expect("sink wired");
    assert!(sink.send(fake_event(Some("s7"))));
    assert_eq!(sub.recv().await.unwrap().sid.as_deref(), Some("s7"));
}

/// A managed session whose own principal never authenticated is running its
/// patele tools as the MACHINE (measured on acp 1.0.0: the vendor serves
/// the same-named `patele` entry from its own global config and no vendor
/// lever closes that door — see
/// `patele_harness::execution::mcp_config`'s module doc). Nothing about such
/// a session looks broken, so the ONLY way an operator learns is if patele
/// says it: a log line plus the `SessionLifecycle` signal the web event
/// stream already renders. A healthy session must stay silent, or the signal
/// is noise nobody reads.
#[tokio::test]
async fn principal_never_used_raises_an_operator_visible_signal() {
    let adapter: Arc<dyn HarnessAdapter + Send + Sync> = Arc::new(FakeAdapter::default());
    let mut gw = Gateway::new(adapter, "demo", std::env::temp_dir());
    let mut sub = gw.subscribe_events();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(tx);

    // Minted but never presented — the defect's exact shape.
    gw.principals.reserve(
        "s41",
        "sekret",
        crate::principals::PrincipalFacts::new("demo", "", 0),
    );
    gw.assert_principal_reached_the_session("s41");
    let ev = sub
        .try_recv()
        .expect("a degraded identity must be broadcast");
    assert_eq!(ev.sid.as_deref(), Some("s41"));
    match &ev.kind {
        GatewayEventKind::SessionLifecycle { state, reason } => {
            assert_eq!(state, "identity_degraded");
            assert!(
                reason.contains("principal"),
                "the reason must name the cause, got: {reason}"
            );
        }
        other => panic!("expected SessionLifecycle, got {other:?}"),
    }

    // Once the session HAS authenticated with its own credential there is
    // nothing to report, on this call or any later one.
    assert!(
        gw.principals.verify("s41", "sekret").is_some(),
        "verify records first use"
    );
    gw.assert_principal_reached_the_session("s41");
    assert!(
        sub.try_recv().is_err(),
        "a healthy principal must emit nothing"
    );
}

/// v0.8.24 A-U3 — an explicit `SpawnTuning` (composer model + effort)
/// reaches the adapter's `SpawnCtx`, and the explicit model beats the
/// role's `model:` frontmatter; without tuning the role default holds
/// and effort stays `None`.
#[tokio::test]
async fn create_session_api_threads_model_and_effort_into_spawn_ctx() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role_with_model(tmp.path(), "reviewer", Some("sonnet"));
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    // Explicit tuning wins over the role frontmatter.
    let created = gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning {
                mode: None,
                model: Some("future-model-from-vendor".into()),
                effort: Some("max".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(created.sid, "s1");

    // No tuning → role frontmatter model, no effort.
    gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
        )
        .await
        .unwrap();

    // Whitespace-only tuning normalizes to None (role default holds).
    gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning {
                mode: None,
                model: Some("  ".into()),
                effort: Some("".into()),
            },
        )
        .await
        .unwrap();

    let tunings = fake.spawn_tunings.lock().await.clone();
    // pi resolves the role's `model:` frontmatter inside the adapter (a
    // nested `pi.model` outranks the generic key — see pi_rpc::role), so
    // the generic role model is deliberately NOT threaded through
    // SpawnCtx: doing so would look like an explicit caller pick and
    // wrongly outrank `pi.model`. Without an explicit tuning SpawnCtx.model
    // stays None; only the explicit composer choice (#1) reaches it, and
    // whitespace-only tuning (#3) normalizes to None.
    assert_eq!(
        tunings,
        vec![
            (Some("future-model-from-vendor".into()), Some("max".into())),
            (None, None),
            (None, None),
        ]
    );
}

/// A spawn-time pick must survive the session, not just its first process.
/// `meta.json` persisted `model` but not `effort`, so every re-spawn path
/// (resume a dead session, `/role` switch, daemon-restart rebuild) restored
/// the model and reset the effort to the vendor default — one axis of the
/// same explicit choice silently evaporating, with a live sid to suggest
/// nothing had happened.
#[tokio::test]
async fn an_explicit_effort_survives_a_respawn() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role_with_model(tmp.path(), "reviewer", None);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning {
                mode: None,
                model: Some("opus".into()),
                effort: Some("xhigh".into()),
            },
        )
        .await
        .unwrap();

    // Both axes are on disk — meta.json is the session SoT every re-spawn
    // path rebuilds from.
    let meta = read_session_meta(tmp.path(), "s1").expect("meta written");
    assert_eq!(meta.model.as_deref(), Some("opus"));
    assert_eq!(meta.effort.as_deref(), Some("xhigh"));

    // Stop it, then resume by sid — the rebuild-from-meta path a daemon
    // restart, a capacity eviction and a web resume all share. The re-spawn
    // must carry BOTH axes, not just the model.
    gateway.stop_session_detached("s1").await.ok();
    gateway
        .resume_stopped_session("s1", "user:web-api", Some("alpha"))
        .await
        .expect("resume");
    let last = fake.spawn_tunings.lock().await.last().cloned();
    assert_eq!(
        last,
        Some((Some("opus".into()), Some("xhigh".into()))),
        "a resumed session re-spawns with the effort it was created with"
    );
}

/// Write `status.json` exactly as a harness status tap does at a turn
/// boundary: the model the VENDOR reported (with its `[1m]` tag), the
/// effort it actually applied, and the generation of the thread that
/// observed them. `generation: None` is a file written before the stamp
/// existed.
fn tap_status(project_dir: &Path, sid: &str, model: &str, effort: &str, generation: Option<u64>) {
    patele_harness::execution::session_status::write_status_file(
        project_dir,
        sid,
        &ThreadStatus {
            model: Some(model.to_string()),
            context: None,
            effort: Some(effort.to_string()),
            goal: None,
            stop_hook_blocks: None,
            generation,
        },
    );
}

/// The generation the gateway stamped on `sid`'s CURRENT thread — what a
/// live tap would write with.
fn live_generation(gateway: &Gateway, sid: &str) -> Option<u64> {
    gateway.sessions.get(sid).map(|s| s.generation)
}

/// `docs-local/issues/#14②` — "released" must not mean "quietly retuned".
/// A session the owner had put on `claude-fable-5-1[1m] · max` came back
/// from an idle release running `claude-sonnet-5 · xhigh`: every re-spawn
/// path sourced both axes from `meta.json` (frozen at spawn) and never
/// looked at `status.json`, where the tap records what the vendor itself
/// reported for every turn — the only persisted home of the live `/model`
/// switch, and the only one that carries the `[1m]` tag.
///
/// Covers both rebuild planners: the dead-child resume
/// (`plan_resume_dead_session`) and the rebuild-from-meta core
/// (`plan_session_rebuild`, shared by the daemon-restart restore, `/use`
/// cold resume and external adopt).
#[tokio::test]
async fn a_respawn_comes_back_on_the_model_and_effort_the_vendor_reported() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role_with_model(tmp.path(), "reviewer", None);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    // Spawned on one tuning…
    gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning {
                mode: None,
                model: Some("claude-sonnet-5".into()),
                effort: Some("xhigh".into()),
            },
        )
        .await
        .unwrap();
    // …and then moved off it live, in the session (`/model` + an effort the
    // vendor resolved for itself). Neither reaches meta.json.
    tap_status(
        tmp.path(),
        "s1",
        "claude-fable-5-1[1m]",
        "max",
        live_generation(&gateway, "s1"),
    );
    let meta = read_session_meta(tmp.path(), "s1").expect("meta written");
    assert_eq!(meta.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(meta.effort.as_deref(), Some("xhigh"));

    // Rung 1 — the child died (crash / OOM / a released stream-json body).
    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("claude-fable-5-1[1m]".into()), Some("max".into()))),
        "a dead-child resume comes back on the model and effort the session was RUNNING"
    );

    // Rung 2 — the rebuild-from-meta core (daemon restart / `/use` cold
    // resume / external adopt all funnel through it).
    gateway.stop_session_detached("s1").await.ok();
    gateway
        .resume_stopped_session("s1", "user:web-api", Some("alpha"))
        .await
        .expect("resume");
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("claude-fable-5-1[1m]".into()), Some("max".into()))),
        "…and so does the rebuild-from-meta path"
    );
}

/// `docs-local/issues/#203` — a re-spawn that came back on a NEW vendor
/// thread (the adapter's resume-first ladder fell back to a fresh start:
/// legacy harness `thread/resume` on an archived thread) must re-key
/// `meta.vendor_uuid`, or the next cold resume retries the dead thread,
/// falls back again and loses the context a second time (s932). Covers
/// both applies: dead-child resume and rebuild-from-meta.
#[tokio::test]
async fn a_respawn_on_a_new_vendor_thread_rekeys_the_resume_id_in_meta() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role_with_model(tmp.path(), "reviewer", None);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    *fake.next_vendor_uuid.lock().unwrap() = Some("thread-a".into());
    gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning {
                mode: None,
                model: None,
                effort: None,
            },
        )
        .await
        .unwrap();
    let meta = read_session_meta(tmp.path(), "s1").expect("meta written");
    assert_eq!(
        meta.vendor_uuid, "thread-a",
        "spawn records the vendor's id"
    );

    // Rung 1 — the dead-child resume comes back on a fresh thread.
    *fake.next_vendor_uuid.lock().unwrap() = Some("thread-b".into());
    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        read_session_meta(tmp.path(), "s1").unwrap().vendor_uuid,
        "thread-b",
        "a dead-child resume re-keys meta to the thread it actually came back on"
    );

    // Rung 2 — the rebuild-from-meta core (daemon restart / `/use` cold
    // resume / external adopt all funnel through it).
    *fake.next_vendor_uuid.lock().unwrap() = Some("thread-c".into());
    gateway.stop_session("s1").await.ok();
    gateway
        .resume_stopped_session("s1", "user:web-api", Some("alpha"))
        .await
        .expect("resume");
    assert_eq!(
        read_session_meta(tmp.path(), "s1").unwrap().vendor_uuid,
        "thread-c",
        "…and so does the rebuild-from-meta path"
    );

    // Same thread back = nothing to re-key (no spurious meta rewrite).
    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        read_session_meta(tmp.path(), "s1").unwrap().vendor_uuid,
        "thread-c"
    );
}

/// The other half of the precedence: with no observation to honour, a
/// re-spawn replays what the spawn ASKED for. A session that never ran a
/// turn has no `status.json` at all, and one whose vendor has no effort
/// axis has no `effort` in it — neither may erase the request.
///
/// Deliberately green both before and after the `status.json` rung existed:
/// it guards the FALLBACK, so it is the test that would catch an
/// over-correction rather than the missing rung.
#[tokio::test]
async fn a_respawn_without_an_observation_replays_the_spawn_request() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role_with_model(tmp.path(), "reviewer", None);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning {
                mode: None,
                model: Some("opus".into()),
                effort: Some("xhigh".into()),
            },
        )
        .await
        .unwrap();

    // No status.json — the session never completed a turn.
    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("opus".into()), Some("xhigh".into()))),
        "with nothing observed, the spawn-time request stands"
    );

    // A status.json that names neither axis is equally not an observation
    // (an empty effort string is what a vendor with no effort axis leaves).
    patele_harness::execution::session_status::write_status_file(
        tmp.path(),
        "s1",
        &ThreadStatus {
            generation: None,
            model: None,
            context: None,
            effort: Some("   ".into()),
            goal: None,
            stop_hook_blocks: None,
        },
    );
    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("opus".into()), Some("xhigh".into()))),
        "a blank observation does not erase the request either"
    );
}

/// The daemon-restart leg end to end: `status.json` is on disk, so the
/// session's live tuning survives the process that observed it. This is
/// the shape the owner actually hit — the daemon restarts, the next
/// message cold-resumes the session, and it must not come back retuned.
#[tokio::test]
async fn a_restart_rebuild_comes_back_on_the_reported_model() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let fake = Arc::new(FakeAdapter::default());
    {
        let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi")
            .await
            .unwrap();
        tap_status(
            &alpha,
            "s1",
            "claude-fable-5-1[1m]",
            "max",
            live_generation(&gateway, "s1"),
        );
    }

    let mut restarted = Gateway::new(fake.clone(), "alpha", alpha);
    restarted.enable_persistence(tmp.path()).unwrap();
    restarted.reconcile_restored_sessions().await;
    // The next message revives s1 through the rebuild core.
    restarted
        .handle_text("mock", "chat-1", "alice", "still here?")
        .await
        .unwrap();
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("claude-fable-5-1[1m]".into()), Some("max".into()))),
        "a restart must not silently retune the session"
    );
}

// ── issue #14② — which THREAD's observation counts ──────────────────────
//
// A sid outlives its threads, so `status.json` alone cannot say whether an
// observation describes the thread running now or the one a `/role` switch
// retired. Every writer stamps its generation; `model_pinned_generation`
// records the generation from which an observed MODEL counts. These four
// tests pin the whole rule at the data level — no races to simulate,
// because the mechanism does not depend on winning one.

/// Set up `/role`-switched s1 and hand back the gateway plus the retired
/// and current generations. `cto` pins no model; `reviewer` pins one.
async fn role_switched_session(tmp: &tempfile::TempDir) -> (Gateway, Arc<FakeAdapter>, u64, u64) {
    seed_role(tmp.path(), "cto");
    seed_role_with_model(tmp.path(), "reviewer", Some("claude-opus-5"));
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    let retired = live_generation(&gateway, "s1").expect("s1 is live");
    gateway
        .handle_text("mock", "chat-1", "alice", "/role reviewer")
        .await
        .unwrap();
    let current = live_generation(&gateway, "s1").expect("s1 is live");
    assert!(current > retired, "a re-spawn mints a fresh generation");
    assert_eq!(
        read_session_meta(tmp.path(), "s1")
            .expect("meta written")
            .model_pinned_generation,
        Some(current),
        "`/role` pins the NEW thread's generation"
    );
    (gateway, fake, retired, current)
}

/// The BLOCK's case, at the data level: the retired thread's status tap
/// wakes from an awaited probe AFTER the switch and writes. Its stamp is
/// the OLD generation, so it cannot satisfy the pin — the re-spawn comes
/// back on the new role's model. Nothing had to stop that write, which is
/// the point: the previous design tried to erase it and lost the race.
#[tokio::test]
async fn an_observation_from_the_retired_generation_cannot_retune_a_role_switch() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut gateway, fake, retired, _current) = role_switched_session(&tmp).await;

    tap_status(
        tmp.path(),
        "s1",
        "claude-fable-5-1[1m]",
        "max",
        Some(retired),
    );

    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("claude-opus-5".into()), Some("max".into()))),
        "the retired generation's model is ignored; its EFFORT still carries"
    );
}

/// …and the moment the NEW thread reports, the pin is satisfied by the
/// stamp itself. Nothing clears it — a pin is a floor, not a flag.
#[tokio::test]
async fn an_observation_from_the_new_generation_satisfies_the_pin() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut gateway, fake, _retired, current) = role_switched_session(&tmp).await;

    tap_status(
        tmp.path(),
        "s1",
        "claude-fable-5-1[1m]",
        "max",
        Some(current),
    );

    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("claude-fable-5-1[1m]".into()), Some("max".into()))),
        "this thread's own observation outranks the role's model again"
    );
}

/// The owner's actual requirement: with NO pin, an idle release and resume
/// replay the last observation whatever generation made it. This is the
/// common path — the pin only ever exists between a `/role` switch and the
/// new thread's first report.
#[tokio::test]
async fn with_no_pin_a_resume_replays_the_last_observation() {
    let tmp = tempfile::tempdir().unwrap();
    seed_role_with_model(tmp.path(), "reviewer", None);
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning {
                mode: None,
                model: Some("claude-sonnet-5".into()),
                effort: Some("xhigh".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        read_session_meta(tmp.path(), "s1")
            .expect("meta written")
            .model_pinned_generation,
        None,
        "an ordinary spawn takes its model from the request; nothing to pin"
    );

    // An observation from some ANCIENT generation still counts.
    tap_status(tmp.path(), "s1", "claude-fable-5-1[1m]", "max", Some(1));
    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("claude-fable-5-1[1m]".into()), Some("max".into()))),
        "no pin ⇒ replay what the session was RUNNING"
    );
}

/// A `status.json` written before the stamp existed carries no generation.
/// It cannot prove which thread made it, so it satisfies no pin — but with
/// no pin set there is nothing to prove, and it is trusted as before.
#[tokio::test]
async fn an_unstamped_observation_is_trusted_only_without_a_pin() {
    // With a pin: unusable for the model, still usable for the effort.
    let pinned = tempfile::tempdir().unwrap();
    let (mut gateway, fake, _retired, _current) = role_switched_session(&pinned).await;
    tap_status(pinned.path(), "s1", "claude-fable-5-1[1m]", "max", None);
    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        fake.spawn_tunings.lock().await.last().cloned(),
        Some((Some("claude-opus-5".into()), Some("max".into()))),
        "an unstamped observation cannot satisfy a pin"
    );

    // Without a pin: unchanged from before the stamp existed.
    let plain = tempfile::tempdir().unwrap();
    seed_role_with_model(plain.path(), "cto", None);
    let fake2 = Arc::new(FakeAdapter::default());
    let mut gateway2 = Gateway::new(fake2.clone(), "alpha", plain.path());
    gateway2
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    tap_status(plain.path(), "s1", "claude-fable-5-1[1m]", "max", None);
    fake2.live.store(false, Ordering::SeqCst);
    gateway2.resume_dead_session("s1").await.expect("resume");
    assert_eq!(
        fake2.spawn_tunings.lock().await.last().cloned(),
        Some((Some("claude-fable-5-1[1m]".into()), Some("max".into()))),
        "a legacy file is still an observation when nothing is pinned"
    );
}

/// The generation counter hands out values that end up in DURABLE records —
/// `status.json` stamps and `meta.model_pinned_generation` — so losing the
/// counter file must never let a new thread reuse one. Reusing a generation
/// would let a stale observation satisfy a pin (a silent retune), or strand
/// a pin above a reset counter forever.
#[test]
fn the_generation_counter_only_moves_forward() {
    const NOW: u64 = 1_800_000_000;
    const SEEN: bool = true;
    const BLIND: bool = false;

    // The ONE clock-free branch: a healthy file over a floor the scan
    // certified end to end. A backwards clock step cannot lower it.
    assert_eq!(
        recovered_generation_counter(Some(Ok(9)), 7, NOW, SEEN),
        (9, false)
    );
    assert_eq!(
        recovered_generation_counter(Some(Ok(7)), 7, NOW, SEEN),
        (7, false)
    );
    assert_eq!(
        recovered_generation_counter(Some(Ok(9)), 7, 0, SEEN),
        (9, false)
    );

    // A floor we could not certify is not a floor: even a healthy file
    // resting above it recovers, because the stamp we could not read may
    // be anywhere.
    assert_eq!(
        recovered_generation_counter(Some(Ok(9)), 7, NOW, BLIND),
        (NOW, true)
    );

    // Recovery clears the wall clock, not just the floor the scan could
    // SEE: every generation issued before a recovery is far below
    // unix-seconds.
    assert_eq!(
        recovered_generation_counter(Some(Ok(3)), 7, NOW, SEEN),
        (NOW, true)
    );
    assert_eq!(
        recovered_generation_counter(None, 7, NOW, SEEN),
        (NOW + 1, true)
    );
    assert_eq!(
        recovered_generation_counter(Some("bogus".parse::<u64>()), 7, NOW, SEEN),
        (NOW + 1, true)
    );

    // …and when the data floor is somehow ABOVE the clock, the data wins:
    // `max` only ever raises.
    assert_eq!(
        recovered_generation_counter(Some(Ok(3)), NOW + 50, NOW, SEEN),
        (NOW + 50, true)
    );
    assert_eq!(
        recovered_generation_counter(None, NOW + 50, NOW, SEEN),
        (NOW + 51, true)
    );

    // A clock stuck at the epoch degrades to the old floor-only rule
    // rather than to something lower.
    assert_eq!(recovered_generation_counter(None, 7, 0, SEEN), (8, true));
    assert_eq!(recovered_generation_counter(None, 0, 0, SEEN), (1, true));
}

/// A reader that fails on demand, so the "could not read" paths are
/// exercised on ANY uid — `chmod 000` is a no-op for root, which is exactly
/// the uid CI runs as.
struct FailingRecords {
    /// A real on-disk meta, cloned per requested sid (so the fixture never
    /// hand-lists `SessionMeta`'s fields and cannot drift from it).
    template: SessionMeta,
    pins: Vec<(String, Option<u64>)>,
    stamps: BTreeMap<String, u64>,
    meta_fails: bool,
    status_fails_for: Option<String>,
}

impl SessionRecordReader for FailingRecords {
    fn metas(&self, project_dir: &Path) -> (Vec<SessionMeta>, Vec<(PathBuf, std::io::Error)>) {
        if self.meta_fails {
            return (
                vec![],
                vec![(
                    project_dir.join(".patele/chat"),
                    std::io::Error::from(std::io::ErrorKind::PermissionDenied),
                )],
            );
        }
        let metas = self
            .pins
            .iter()
            .map(|(sid, pin)| {
                let mut meta = self.template.clone();
                meta.sid = sid.clone();
                meta.model_pinned_generation = *pin;
                meta
            })
            .collect();
        (metas, vec![])
    }

    fn status(
        &self,
        _project_dir: &Path,
        sid: &str,
    ) -> Result<Option<patele_harness::ThreadStatus>, std::io::Error> {
        if self.status_fails_for.as_deref() == Some(sid) {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        Ok(self.stamps.get(sid).map(|g| patele_harness::ThreadStatus {
            generation: Some(*g),
            ..Default::default()
        }))
    }
}

/// A record the scan could not READ is not a record that does not exist.
/// Whichever of the two files is unreadable — the meta or the
/// `status.json` — the floor stops being certifiable, so even a healthy
/// counter file recovers above the wall clock rather than resting on a
/// number that could sit below a stamp we never saw.
#[tokio::test]
async fn an_unreadable_record_forces_a_clock_recovery_whichever_file_it_is() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    gateway.enable_persistence(tmp.path()).unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi")
        .await
        .unwrap();
    let template = read_session_meta(tmp.path(), "s1").expect("meta written");

    // (i) the META is unreadable, hiding a stamp of 7.
    let hidden_meta = FailingRecords {
        template: template.clone(),
        stamps: BTreeMap::new(),
        pins: vec![],
        meta_fails: true,
        status_fails_for: None,
    };
    let (floor, unreadable) = gateway.observed_generation_floor_with(&hidden_meta);
    assert_eq!((floor, unreadable), (0, 1), "the omission is reported");
    let (next, recovered) =
        recovered_generation_counter(Some(Ok(3)), floor, unix_seconds_now(), unreadable == 0);
    assert!(recovered && next >= unix_seconds_now());
    assert!(next > 7, "a stamp of 7 can never be re-issued, got {next}");

    // (ii) the meta reads fine; its `status.json` does not.
    let hidden_status = FailingRecords {
        template: template.clone(),
        stamps: BTreeMap::new(),
        pins: vec![("s1".into(), None)],
        meta_fails: false,
        status_fails_for: Some("s1".into()),
    };
    let (floor, unreadable) = gateway.observed_generation_floor_with(&hidden_status);
    assert_eq!(
        (floor, unreadable),
        (0, 1),
        "an unreadable status.json counts exactly like an unreadable meta"
    );
    let (next, recovered) =
        recovered_generation_counter(Some(Ok(3)), floor, unix_seconds_now(), unreadable == 0);
    assert!(recovered && next >= unix_seconds_now());
    assert!(next > 7, "a stamp of 7 can never be re-issued, got {next}");

    // (iii) everything readable: the floor is certified, and a healthy
    // counter file above it is taken verbatim — the clock is not consulted.
    let all_readable = FailingRecords {
        template,
        stamps: BTreeMap::from([("s1".to_string(), 5u64)]),
        pins: vec![("s1".into(), Some(4))],
        meta_fails: false,
        status_fails_for: None,
    };
    let (floor, unreadable) = gateway.observed_generation_floor_with(&all_readable);
    assert_eq!(
        (floor, unreadable),
        (5, 0),
        "the floor is the highest of the pin and the stamp"
    );
    assert_eq!(
        recovered_generation_counter(Some(Ok(9)), floor, unix_seconds_now(), unreadable == 0),
        (9, false),
        "a certified floor under a healthy counter never touches the clock"
    );
}

/// End to end for the same rule: the counter file is destroyed, but a
/// session's `meta` pin and `status.json` stamp still claim generation 7.
/// The next spawn must stamp ABOVE that, or the pin would be satisfied by
/// the retired thread's observation.
#[tokio::test]
async fn a_wiped_generation_counter_recovers_from_the_durable_record() {
    for (label, planted) in [("missing", None), ("rolled back", Some("3"))] {
        let tmp = tempfile::tempdir().unwrap();
        let alpha = tmp.path().join("alpha");
        std::fs::create_dir_all(&alpha).unwrap();
        seed_role_with_model(&alpha, "cto", None);
        {
            let fake = Arc::new(FakeAdapter::default());
            let mut gateway = Gateway::new(fake, "alpha", alpha.clone());
            gateway.enable_persistence(tmp.path()).unwrap();
            gateway
                .handle_text("mock", "chat-1", "alice", "/new pi cto")
                .await
                .unwrap();
            // The durable record claims generation 7 on both axes.
            let mut meta = read_session_meta(&alpha, "s1").expect("meta written");
            meta.model_pinned_generation = Some(7);
            patele_harness::write_session_meta(&alpha, &meta).unwrap();
            tap_status(&alpha, "s1", "claude-fable-5-1[1m]", "max", Some(7));
        }
        // ...and the counter file is lost or rolled back under it.
        let counter = crate::next_generation_path_in(tmp.path());
        match planted {
            None => std::fs::remove_file(&counter).unwrap(),
            Some(v) => std::fs::write(&counter, v).unwrap(),
        }

        let fake = Arc::new(FakeAdapter::default());
        let mut restarted = Gateway::new(fake, "alpha", alpha.clone());
        restarted.enable_persistence(tmp.path()).unwrap();
        let minted = restarted.next_live_generation();
        assert!(
            minted >= 8,
            "{label}: the next generation must clear everything on disk, got {minted}"
        );
        // Above the WALL CLOCK too, so it also clears records the scan
        // could not read (a permission-denied or satellite project).
        assert!(
            minted >= unix_seconds_now(),
            "{label}: a recovered generation must clear unseen records too, got {minted}"
        );
        // The recovery is durable immediately, like any minted generation.
        let persisted: u64 = std::fs::read_to_string(&counter)
            .expect("recovered counter persisted")
            .trim()
            .parse()
            .expect("counter is a number");
        assert!(persisted >= 8, "{label}: recovery persisted {persisted}");
    }
}

/// A project whose sessions cannot be read is NOT "a project with no
/// sessions": its pins and stamps still exist, so the counter must recover
/// above the wall clock rather than trusting a floor it could not compute —
/// and the omission has to be reported, not swallowed.
///
/// This is the BELT: it proves the real `chmod`-denied path end to end, but
/// it can only do so as a non-root uid. The rule itself is carried on every
/// uid by `an_unreadable_record_forces_a_clock_recovery_whichever_file_it_is`,
/// which injects the failure instead — so skipping here leaves no gap, and
/// the skip is announced rather than silently green.
#[tokio::test]
async fn an_unreadable_project_is_reported_and_cannot_lower_the_floor() {
    // `chmod 000` does not stop root, so there is nothing to observe there.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!(
            "skipped as root: chmod cannot deny root; the injected-failure test \
             `an_unreadable_record_forces_a_clock_recovery_whichever_file_it_is` \
             carries this rule on every uid"
        );
        return;
    }
    /// Restore the mode whatever the test does, so the tempdir can clean up.
    struct RestoreMode(std::path::PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    seed_role_with_model(&alpha, "cto", None);
    {
        let fake = Arc::new(FakeAdapter::default());
        let mut gateway = Gateway::new(fake, "alpha", alpha.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi cto")
            .await
            .unwrap();
        tap_status(&alpha, "s1", "claude-fable-5-1[1m]", "max", Some(7));
    }

    // The scan can no longer see that session's stamp…
    let chat = alpha.join(".patele").join("chat");
    let _restore = RestoreMode(chat.clone());
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&chat, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    // …and the counter file is gone.
    std::fs::remove_file(crate::next_generation_path_in(tmp.path())).unwrap();

    let fake = Arc::new(FakeAdapter::default());
    let mut restarted = Gateway::new(fake, "alpha", alpha.clone());
    restarted.enable_persistence(tmp.path()).unwrap();

    // The omission is surfaced, not swallowed.
    let (floor, unreadable) = restarted.observed_generation_floor();
    assert_eq!(floor, 0, "the stamp is genuinely invisible to the scan");
    assert_eq!(unreadable, 1, "…and the project is REPORTED as unreadable");

    // Reuse is impossible anyway: the recovery cleared the wall clock.
    let minted = restarted.next_live_generation();
    assert!(
        minted > 7,
        "an unreadable project must not let generation 7 be re-issued, got {minted}"
    );
    assert!(minted >= unix_seconds_now(), "recovered above the clock");
}

/// A resume spawns a NEW thread, so its generation must be minted ONCE and
/// be the same value in two places: the `SpawnCtx` the adapter stamps its
/// observations with, and `GatewaySession.generation` in the live map.
/// They used to disagree — the plan passed the OLD entry's epoch to the
/// adapter while apply minted a second one for the live map — so a pin
/// could be judged against a generation no thread had ever written.
#[tokio::test]
async fn a_resumed_thread_stamps_the_generation_the_live_map_holds() {
    let tmp = tempfile::tempdir().unwrap();
    seed_role_with_model(tmp.path(), "cto", None);
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();

    fake.live.store(false, Ordering::SeqCst);
    gateway.resume_dead_session("s1").await.expect("resume");

    let installed = live_generation(&gateway, "s1").expect("s1 is live");
    let stamped = fake
        .spawn_generations
        .lock()
        .await
        .last()
        .copied()
        .expect("the resume spawned a thread");
    assert_eq!(
        stamped, installed,
        "the resumed thread stamps the generation the live map holds"
    );
}

// ----- P2a wrap_inbound (turn-text + attachment paths) ----------

use crate::transport::AttachmentKind;

fn img(path: &str) -> ChannelAttachment {
    ChannelAttachment {
        kind: AttachmentKind::Image,
        file_name: "shot.png".into(),
        local_path: path.into(),
        mime: Some("image/png".into()),
        size: Some(10),
    }
}

#[test]
fn wrap_inbound_no_attachments_is_unchanged() {
    // The text-only path must be byte-identical to today's behavior
    // so every existing handle_text test stays valid.
    assert_eq!(
        wrap_inbound("telegram", "c1", "alice", "tg-9", "hello", &[]),
        "hello"
    );
}

#[test]
fn wrap_inbound_names_image_path_in_channel_tag() {
    let turn = wrap_inbound(
        "telegram",
        "c1",
        "alice",
        "tg-9",
        "这是报错",
        &[img("/abs/inbound/tg-9-shot.png")],
    );
    assert!(turn.contains("<channel "), "missing channel tag: {turn}");
    assert!(turn.contains("source=\"telegram\""));
    assert!(turn.contains("chat_id=\"c1\""));
    assert!(turn.contains("image_path=\"/abs/inbound/tg-9-shot.png\""));
    assert!(turn.contains("这是报错"));
    assert!(turn.trim_end().ends_with("</channel>"));
}

#[test]
fn wrap_inbound_file_uses_file_path_and_lists_extras() {
    let atts = vec![
        img("/abs/a.png"),
        ChannelAttachment {
            kind: AttachmentKind::File,
            file_name: "log.txt".into(),
            local_path: "/abs/b.log".into(),
            mime: None,
            size: None,
        },
    ];
    let turn = wrap_inbound("telegram", "c1", "alice", "tg-9", "see these", &atts);
    // First attachment becomes a tag attribute, extras become body lines.
    assert!(turn.contains("image_path=\"/abs/a.png\""));
    assert!(turn.contains("[attachment file_path=\"/abs/b.log\"]"));
}

/// `(model_id, effort)` captured from a `SpawnCtx` (clippy type_complexity).
type CapturedTuning = (Option<String>, Option<String>);

#[derive(Debug)]
struct TestStartBarrier {
    armed: std::sync::atomic::AtomicBool,
    entered: AtomicUsize,
    entered_notify: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
}

impl Default for TestStartBarrier {
    fn default() -> Self {
        Self {
            armed: std::sync::atomic::AtomicBool::new(false),
            entered: AtomicUsize::new(0),
            entered_notify: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        }
    }
}

impl TestStartBarrier {
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    async fn wait_until_entered(&self, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while self.entered.load(Ordering::SeqCst) < count {
                self.entered_notify.notified().await;
            }
        })
        .await
        .expect("vendor start reaches the controlled barrier");
    }

    fn release_all(&self) {
        self.release.add_permits(64);
    }
}

#[derive(Debug)]
struct FakeAdapter {
    vendor: AgentVendor,
    starts: AtomicUsize,
    submissions: Arc<Mutex<Vec<(String, String)>>>,
    routings: Arc<Mutex<Vec<TurnRouting>>>,
    degrade_inject_to_queue: bool,
    events: Arc<Mutex<VecDeque<(String, ThreadEvent)>>>,
    /// Per-thread-identity wakeups. `events()` waits here rather than
    /// terminating when the queue is momentarily empty (that fixes the
    /// multi-thread runtime race where the pump polls before `submit_turn`).
    ///
    /// Keyed by identity because ONE shared `Notify` hands its single
    /// permit to an ARBITRARY waiter: a pump for a different session wakes,
    /// finds nothing matching its own identity, consumes the permit and
    /// goes back to sleep — stalling the pump the event was actually for.
    /// That was the `turn_answer_*_context_echo_*` CI flake (a
    /// test-double race, never a gateway bug).
    /// One wakeup per identity means a permit can only reach its target.
    events_notify:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Notify>>>>,
    event_delay: std::time::Duration,
    resume_delay: std::time::Duration,
    /// v0.8.21 Wave-2 — delay inside `start_thread` so a test can assert the
    /// batch restore (which cold-starts via `start_thread`) does not hold the
    /// gateway lock across the slow spawn.
    start_delay: std::time::Duration,
    start_barrier: Option<Arc<TestStartBarrier>>,
    resume_started: Arc<AtomicUsize>,
    /// Recorded `handle_directive` calls (thread id + directive) for
    /// routing + choice-reentry assertions (v0.8.5 D1).
    directives: Arc<Mutex<Vec<(String, Directive)>>>,
    /// Scripted outcomes popped in order by `handle_directive` (e.g. a
    /// `NeedsChoice`); empty ⇒ a `Done` echo.
    directive_script: Arc<Mutex<VecDeque<DirectiveOutcome>>>,
    /// Status returned by `thread_status` (v0.8.5 P3).
    status: Arc<Mutex<ThreadStatus>>,
    turn_boundary_status: Option<ThreadStatus>,
    /// v0.8.7 W2 — `SpawnCtx::permission_mode` captured per start_thread,
    /// in spawn order, so a test can assert the gateway threaded the right
    /// posture (skip vs hitl) down to the adapter.
    spawn_modes: Arc<Mutex<Vec<PermissionMode>>>,
    /// v0.8.7 review-fix (R-M1) — `SpawnCtx::secret` captured per
    /// start_thread so a test can assert the minted per-session secret was
    /// threaded into the spawn env.
    spawn_secrets: Arc<Mutex<Vec<String>>>,
    /// v0.8.24 A-U3 — `(model_id, effort)` captured per start_thread so a
    /// test can assert an explicit composer choice reached the SpawnCtx.
    spawn_tunings: Arc<Mutex<Vec<CapturedTuning>>>,
    /// `SpawnCtx::generation` captured per start_thread, so a test can assert
    /// the thread was stamped with the generation the live map installs.
    spawn_generations: Arc<Mutex<Vec<u64>>>,
    /// #236 — the cswap account id (`None` = default login) per start_thread.
    /// #203 — when set, every `start_thread` reports this id as
    /// `raw_extras.vendor_uuid` (a vendor whose resume ladder fell back to
    /// a fresh thread). `None` = no vendor id (the default `{}` extras).
    next_vendor_uuid: Arc<std::sync::Mutex<Option<String>>>,
    /// v0.8.11 E4 — when set, `submit_turn` ALSO enqueues a `TurnCompleted`
    /// after the `AgentMessage` (mirrors a real adapter's turn boundary).
    /// Off by default so the sync-drain tests (which only take the first
    /// text-bearing event) don't leave a stale `TurnCompleted` queued.
    emit_turn_boundary: bool,
    /// Number of assistant messages emitted inside one vendor turn.
    assistant_messages: usize,
    /// Text carried on `TurnCompleted.conclusion` — what a real Pi turn
    /// stamps when it narrated before its receipt (issue #196). Off by
    /// default, which is precisely why the fake could not catch GitHub #197:
    /// accounting that value-matched `conclusion: None` stayed green here
    /// while every narrated live turn went unbilled.
    turn_conclusion: Option<String>,
    /// Emit the turn boundary with NO assistant message — a successful turn
    /// that produced no answer text (a pure tool run, or an answer the
    /// vendor swallowed). Its tokens are still paid for.
    suppress_answer: bool,
    /// Emit the structured paneless turn-start boundary before reply data.
    /// Opt-in so timing-sensitive tests can pause between start/completion.
    emit_turn_started: bool,
    /// Emit a structured terminal vendor failure instead of a normal
    /// assistant answer/boundary. Models the legacy harness `error{willRetry:false}` and
    /// ACP prompt-RPC errors after their harness translation.
    turn_failure: Option<String>,
    /// v0.8.19 — thread identities passed to `interrupt_turn`, in call
    /// order, so the `/interrupt` test can assert the gateway invoked the
    /// adapter's interrupt (not destroy).
    interrupts: Arc<Mutex<Vec<String>>>,
    /// `set_session_title` pushes, in call order: `(sid, title, live)` —
    /// `live` records whether a thread handle came with it, which is what
    /// separates a rename on a live session from one on a stopped one.
    title_pushes: Arc<Mutex<Vec<(String, String, bool)>>>,
    /// When set, this fake claims a vendor title surface and answers
    /// `Pushed`; off by default so the honest "this vendor has no title
    /// API" wording stays the default under test.
    title_surface: bool,
    /// Liveness reported by `thread_is_live`. A test flips this to `false`
    /// to simulate the child exiting out from under a held handle (crash /
    /// OOM / long idle); `start_thread` flips it back `true` so a resume
    /// "revives" it — exactly the stream-json dead-child → resume case.
    live: Arc<std::sync::atomic::AtomicBool>,
    /// When set, `in_flight_narration` tries the gateway mutex and records
    /// whether it was FREE at that moment. A vendor call made under the one
    /// global lock puts every route in the daemon behind it, so the read
    /// path's discipline — resolve under the lock, release, THEN ask the
    /// adapter — has to be checkable rather than asserted in a comment.
    lock_probe: std::sync::Mutex<Option<std::sync::Weak<tokio::sync::Mutex<Gateway>>>>,
    /// What the probe last saw. `false` until it has run.
    lock_was_free: AtomicBool,
    /// v0.9 T2 — `close_thread` call count (stop path + discarded zombie
    /// resume both close).
    closes: AtomicUsize,
    /// What `running_tasks` reports. A test seeds a turn-OUTLIVING task
    /// (background shell / workflow / async agent) to prove the idle
    /// sweeper never lets go of a session whose vendor is still carrying
    /// work.
    running_tasks: Arc<Mutex<Vec<RunningTask>>>,
    /// Thread identities whose `running_tasks` probe panics, and sids
    /// whose `recover_unobserved_turn` panics — one poison row in a
    /// sweep. `recovered_for` records every recovery asked for.
    panic_running_tasks_for: Arc<std::sync::Mutex<HashSet<String>>>,
    panic_recover_for: Arc<std::sync::Mutex<HashSet<String>>>,
    recovered_for: Arc<std::sync::Mutex<Vec<String>>>,
    /// Monotone submission counter, so every accepted message gets its OWN
    /// execution-turn id. One id per THREAD was enough while nothing
    /// correlated a completion with the message that asked for it; a
    /// delegation request binds to the turn it will run in, so the double
    /// has to hand out distinct ones or the test could not tell two tasks
    /// apart either (issue #201).
    turn_seq: Arc<AtomicUsize>,
    /// The turn in flight, per thread identity, and the ids waiting behind
    /// it — the FIFO a real queueing adapter owns, so `queue_position` is a
    /// fact here rather than a constant.
    turn_queues: Arc<std::sync::Mutex<std::collections::HashMap<String, FakeTurnQueue>>>,
    /// While set, `events()` emits nothing. Lets a test submit several
    /// tasks into a genuinely busy child and assert their queue positions
    /// without racing the pump.
    events_held: Arc<std::sync::atomic::AtomicBool>,
    /// How many upcoming `start_thread` calls fail (a rejected resume).
    fail_starts: Arc<AtomicUsize>,
    /// What `detached_activity` reports (`None` = no readable record).
    detached_activity: Arc<std::sync::Mutex<Option<patele_harness::DetachedActivity>>>,
}

/// One thread's turn FIFO inside [`FakeAdapter`].
#[derive(Default, Debug)]
struct FakeTurnQueue {
    active: Option<String>,
    waiting: VecDeque<String>,
}

impl Default for FakeAdapter {
    fn default() -> Self {
        Self::new(AgentVendor::Pi)
    }
}

/// A bare gateway whose operator roster names `telegram:339` — exactly what
/// the daemon binds from `credentials.telegram.allowed_chat_ids`. The ACL
/// predicates are instance methods because privilege is CONFIGURATION (a
/// named chat), not a property of the chat's shape: an unnamed chat is a
/// guest, so a test that means "the owner's phone" must say so.
///
/// Hands back the project root alongside the gateway: it is a per-call
/// tempdir (a shared literal path let parallel tests stomp each other's
/// on-disk session state), so the caller must keep it alive.
fn acl_gateway() -> (Gateway, tempfile::TempDir) {
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(
        Arc::new(FakeAdapter::new(AgentVendor::Pi)),
        "alpha",
        proj.path(),
    );
    gateway.bind_operator_allowlist("telegram", ["339".to_string()]);
    (gateway, proj)
}

impl FakeAdapter {
    fn new(vendor: AgentVendor) -> Self {
        Self {
            vendor,
            starts: AtomicUsize::new(0),
            submissions: Arc::new(Mutex::new(Vec::new())),
            routings: Arc::new(Mutex::new(Vec::new())),
            degrade_inject_to_queue: false,
            events: Arc::new(Mutex::new(VecDeque::new())),
            events_notify: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            lock_probe: std::sync::Mutex::new(None),
            lock_was_free: AtomicBool::new(false),
            event_delay: std::time::Duration::ZERO,
            resume_delay: std::time::Duration::ZERO,
            start_delay: std::time::Duration::ZERO,
            start_barrier: None,
            resume_started: Arc::new(AtomicUsize::new(0)),
            directives: Arc::new(Mutex::new(Vec::new())),
            directive_script: Arc::new(Mutex::new(VecDeque::new())),
            status: Arc::new(Mutex::new(ThreadStatus::default())),
            turn_boundary_status: None,
            spawn_modes: Arc::new(Mutex::new(Vec::new())),
            spawn_secrets: Arc::new(Mutex::new(Vec::new())),
            spawn_tunings: Arc::new(Mutex::new(Vec::new())),
            spawn_generations: Arc::new(Mutex::new(Vec::new())),
            next_vendor_uuid: Arc::new(std::sync::Mutex::new(None)),
            emit_turn_boundary: false,
            assistant_messages: 1,
            turn_conclusion: None,
            suppress_answer: false,
            emit_turn_started: false,
            turn_failure: None,
            interrupts: Arc::new(Mutex::new(Vec::new())),
            title_pushes: Arc::new(Mutex::new(Vec::new())),
            title_surface: false,
            live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            closes: AtomicUsize::new(0),
            running_tasks: Arc::new(Mutex::new(Vec::new())),
            panic_running_tasks_for: Arc::default(),
            panic_recover_for: Arc::default(),
            recovered_for: Arc::default(),
            turn_seq: Arc::new(AtomicUsize::new(0)),
            turn_queues: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            events_held: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            detached_activity: Arc::new(std::sync::Mutex::new(None)),
            fail_starts: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The wakeup channel for ONE thread identity, minted on first use.
    /// Producer (`submit_turn` / a test's hand-pushed event) and consumer
    /// (`events`) both route through here, so a permit can never land on a
    /// foreign session's pump.
    fn notify_for(&self, identity: &str) -> Arc<tokio::sync::Notify> {
        let mut waiters = self
            .events_notify
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(waiters.entry(identity.to_string()).or_default())
    }

    /// Wake `identity`'s pump after a test pushed onto `events` by hand
    /// (the scripted-event path, which bypasses `submit_turn`).
    fn wake(&self, identity: &str) {
        self.notify_for(identity).notify_one();
    }

    /// Queue the scripted events one accepted message produces, under the
    /// execution-turn id it was given.
    async fn push_turn_events(
        &self,
        h: &ThreadHandle,
        input: TurnInput,
        turn_id: &str,
    ) -> Result<(), HarnessError> {
        // Model a stream-json child that has exited: a dead session's submit
        // returns the recoverable ThreadDied WITHOUT delivering (so the
        // gateway resumes + retries, and no double-submit is recorded). A
        // resume revives `live` (start_thread sets it true).
        if !self.live.load(Ordering::SeqCst) {
            return Err(HarnessError::ThreadDied(format!(
                "fake child exited: {}",
                h.identity
            )));
        }
        let text = match input {
            TurnInput::UserText(text) => text,
            _ => String::new(),
        };
        self.submissions
            .lock()
            .await
            .push((h.identity.clone(), text.clone()));
        // A submit that panics AFTER the line was delivered — the worst
        // case for anything that retries on failure.
        if text.contains("PANIC_AFTER_DELIVERY") {
            panic!("fake adapter panicked after delivering {text:?}");
        }
        let turn_id = turn_id.to_string();
        if self.emit_turn_started {
            self.events.lock().await.push_back((
                h.identity.clone(),
                ThreadEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                    opening: patele_harness::TurnOpening::Submitted,
                },
            ));
        }
        if let Some(message) = self.turn_failure.as_ref() {
            self.events.lock().await.push_back((
                h.identity.clone(),
                ThreadEvent::TurnFailed {
                    turn_id: turn_id.clone(),
                    err: patele_harness::ThreadErrorEvent {
                        kind: "turn_failed".to_string(),
                        message: message.clone(),
                    },
                    usage: patele_harness::UnifiedTokenUsage {
                        input_tokens: 1_000,
                        output_tokens: 500,
                        reported_cost_usd: Some(0.42),
                        ..Default::default()
                    },
                    model: Some("vendor-reported-model".to_string()),
                },
            ));
        } else {
            for index in 0..self.assistant_messages {
                if self.suppress_answer {
                    break;
                }
                let content = if index.saturating_add(1) == self.assistant_messages {
                    format!("{} echo: {text}", h.identity)
                } else {
                    format!("{} checkpoint {}", h.identity, index.saturating_add(1))
                };
                self.events.lock().await.push_back((
                    h.identity.clone(),
                    ThreadEvent::ItemCompleted {
                        item: ThreadItem {
                            id: format!("msg-{}", index.saturating_add(1)),
                            details: ThreadItemDetails::AgentMessage(content),
                        },
                    },
                ));
            }
            // A real adapter also emits a turn boundary (carrying usage); the
            // stream-json pump mirrors it to progress.jsonl for paneless
            // sessions (v0.8.11 E4). Opt-in (`with_turn_boundary`) so the
            // sync-drain tests don't leave a stale TurnCompleted queued.
            if self.emit_turn_boundary {
                self.events.lock().await.push_back((
                    h.identity.clone(),
                    ThreadEvent::TurnCompleted {
                        turn_id: turn_id.clone(),
                        // Non-zero usage so experience cost_usd prices > 0 for
                        // known models (v0.9 T5 pump writer).
                        usage: patele_harness::UnifiedTokenUsage {
                            input_tokens: 1_000,
                            output_tokens: 500,
                            ..Default::default()
                        },
                        // A real pi turn carries its canonical model; seed
                        // one so the pump's chat_turn_completed mirror exercises
                        // the per-turn model path.
                        model: Some("claude-sonnet-4-6".to_string()),
                        conclusion: self.turn_conclusion.clone(),
                        continuation: patele_harness::TurnContinuation::Settled,
                    },
                ));
            }
        }
        // Wake THIS thread's pump if it is waiting in `events()` for new
        // work. Per-identity so the permit cannot be stolen by another
        // session's pump (see `events_notify`).
        self.wake(&h.identity);
        Ok(())
    }

    /// Reserve the execution-turn id a submission will run in, and say
    /// what the adapter did with the message. Mirrors a real queueing
    /// adapter: an idle thread STARTS a turn, a mid-turn steer JOINS the
    /// one in flight, and a queued message gets its own future turn with a
    /// 1-based position behind whatever is already waiting.
    fn claim_turn_id(
        &self,
        identity: &str,
        routing: TurnRouting,
    ) -> (String, TurnDisposition, Option<usize>) {
        let mut queues = self.turn_queues.lock().unwrap();
        let queue = queues.entry(identity.to_string()).or_default();
        let queued = routing == TurnRouting::Queue
            || (self.degrade_inject_to_queue && routing == TurnRouting::Inject);
        match queue.active.clone() {
            None => {
                let id = self.next_turn_id(identity);
                queue.active = Some(id.clone());
                (id, TurnDisposition::Started, None)
            }
            Some(active) if !queued => (active, TurnDisposition::Injected, None),
            Some(_) => {
                let id = self.next_turn_id(identity);
                queue.waiting.push_back(id.clone());
                (id, TurnDisposition::Queued, Some(queue.waiting.len()))
            }
        }
    }

    fn next_turn_id(&self, identity: &str) -> String {
        let n = self
            .turn_seq
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        format!("turn-{identity}-{n}")
    }

    /// Undo a claim whose message never reached the child.
    fn release_turn_id(&self, identity: &str, turn_id: &str) {
        let mut queues = self.turn_queues.lock().unwrap();
        let Some(queue) = queues.get_mut(identity) else {
            return;
        };
        if queue.active.as_deref() == Some(turn_id) {
            queue.active = queue.waiting.pop_front();
        } else {
            queue.waiting.retain(|waiting| waiting != turn_id);
        }
    }

    /// Opt into emitting a `TurnCompleted` boundary after the answer
    /// (v0.8.11 E4 — drives the stream-json pump's progress.jsonl mirror).
    fn with_turn_boundary(mut self) -> Self {
        self.emit_turn_boundary = true;
        self
    }

    fn with_turn_started(mut self) -> Self {
        self.emit_turn_started = true;
        self
    }

    fn with_assistant_messages(mut self, count: usize) -> Self {
        self.assistant_messages = count.max(1);
        self
    }

    /// Stamp `TurnCompleted.conclusion` — model a turn that narrated
    /// before its receipt, the shape every real Pi turn carries.
    fn with_turn_conclusion(mut self, conclusion: impl Into<String>) -> Self {
        self.turn_conclusion = Some(conclusion.into());
        self
    }

    /// Emit only the turn boundary: a successful turn with no answer text.
    fn with_empty_answer(mut self) -> Self {
        self.suppress_answer = true;
        self
    }

    fn with_turn_boundary_status(mut self, status: ThreadStatus) -> Self {
        self.turn_boundary_status = Some(status);
        self
    }

    fn with_inject_degraded_to_queue(mut self) -> Self {
        self.degrade_inject_to_queue = true;
        self
    }

    fn with_turn_failure(mut self, message: impl Into<String>) -> Self {
        self.turn_failure = Some(message.into());
        self
    }

    /// Opt into a vendor that HAS a session-title surface (pi/legacy harness);
    /// the default fake reports `Unsupported` like an ACP vendor.
    fn with_title_surface(mut self) -> Self {
        self.title_surface = true;
        self
    }

    /// Set the status this fake reports from `thread_status` (P3).
    async fn set_status(&self, status: ThreadStatus) {
        *self.status.lock().await = status;
    }

    fn new_with_event_delay(vendor: AgentVendor, event_delay: std::time::Duration) -> Self {
        Self {
            event_delay,
            ..Self::new(vendor)
        }
    }

    fn with_start_delay(mut self, start_delay: std::time::Duration) -> Self {
        self.start_delay = start_delay;
        self
    }

    /// Report one turn-OUTLIVING background task from `running_tasks`.
    fn with_background_task(self) -> Self {
        self.running_tasks
            .try_lock()
            .expect("uncontended at construction")
            .push(RunningTask {
                task_id: "bg-1".into(),
                kind: "general-purpose".into(),
                description: "long shell".into(),
                task_type: "local_bash".into(),
                started: Instant::now(),
                backgrounded: true,
            });
        self
    }

    /// Watch the gateway mutex from inside `in_flight_narration`.
    fn watch_gateway_lock(&self, gateway: &Arc<tokio::sync::Mutex<Gateway>>) {
        *self.lock_probe.lock().unwrap() = Some(Arc::downgrade(gateway));
        self.lock_was_free.store(false, Ordering::SeqCst);
    }

    /// Was the gateway mutex free the last time the adapter was asked?
    fn lock_was_free(&self) -> bool {
        self.lock_was_free.load(Ordering::SeqCst)
    }

    fn with_start_barrier(mut self, barrier: Arc<TestStartBarrier>) -> Self {
        self.start_barrier = Some(barrier);
        self
    }
}

#[async_trait::async_trait]
impl HarnessAdapter for FakeAdapter {
    async fn detached_activity(
        &self,
        _ctx: &UnobservedTurnCtx,
    ) -> Option<patele_harness::DetachedActivity> {
        *self.detached_activity.lock().unwrap()
    }

    fn name(&self) -> &'static str {
        "fake-gateway"
    }

    fn vendor(&self) -> AgentVendor {
        self.vendor
    }

    async fn start_thread(
        &self,
        spec: &AgentSpecBrief,
        ctx: &SpawnCtx,
    ) -> Result<ThreadHandle, HarnessError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        if self
            .fail_starts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(HarnessError::SpawnFailed(
                "fake: claude --resume rejected".to_string(),
            ));
        }
        if let Some(barrier) = self.start_barrier.as_ref() {
            if barrier.armed.load(Ordering::SeqCst) {
                barrier.entered.fetch_add(1, Ordering::SeqCst);
                barrier.entered_notify.notify_waiters();
                barrier
                    .release
                    .acquire()
                    .await
                    .expect("test barrier stays open")
                    .forget();
            }
        }
        if !self.start_delay.is_zero() {
            tokio::time::sleep(self.start_delay).await;
        }
        self.spawn_modes.lock().await.push(ctx.permission_mode);
        self.spawn_secrets.lock().await.push(ctx.secret.clone());
        self.spawn_tunings
            .lock()
            .await
            .push((ctx.model_id.clone(), ctx.effort.clone()));
        self.spawn_generations.lock().await.push(ctx.generation);
        // A fresh/resumed child is alive.
        self.live.store(true, Ordering::SeqCst);
        let raw_extras = match self.next_vendor_uuid.lock().unwrap().as_deref() {
            Some(uuid) => serde_json::json!({ "vendor_uuid": uuid }),
            None => serde_json::json!({}),
        };
        Ok(ThreadHandle {
            vendor: self.vendor,
            mode: ExecutionMode::Chat,
            identity: format!("{}-{}-{}", ctx.slug, spec.role, ctx.sid),
            started_at: chrono::Utc::now(),
            raw_extras,
        })
    }

    async fn submit_turn(
        &self,
        h: &ThreadHandle,
        input: TurnInput,
    ) -> Result<TurnId, HarnessError> {
        let turn_id = self.claim_turn_id(&h.identity, TurnRouting::Inject).0;
        match self.push_turn_events(h, input, &turn_id).await {
            Ok(()) => Ok(TurnId::new(turn_id)),
            Err(error) => {
                self.release_turn_id(&h.identity, &turn_id);
                Err(error)
            }
        }
    }

    async fn submit_turn_routed(
        &self,
        h: &ThreadHandle,
        input: TurnInput,
        routing: TurnRouting,
    ) -> Result<patele_harness::TurnSubmission, HarnessError> {
        self.routings.lock().await.push(routing);
        // Claim the identity BEFORE the events are queued, exactly as a
        // real adapter reserves the turn a delivered line will open.
        let (turn_id, disposition, position) = self.claim_turn_id(&h.identity, routing);
        if let Err(error) = self.push_turn_events(h, input, &turn_id).await {
            self.release_turn_id(&h.identity, &turn_id);
            return Err(error);
        }
        let turn_id = TurnId::new(turn_id);
        Ok(match disposition {
            TurnDisposition::Started => patele_harness::TurnSubmission::started(turn_id),
            TurnDisposition::Injected => patele_harness::TurnSubmission::injected(turn_id),
            TurnDisposition::Queued => match position {
                Some(position) => patele_harness::TurnSubmission::queued_at(turn_id, position),
                None => patele_harness::TurnSubmission::queued(turn_id),
            },
        })
    }

    /// Report the turn this identity has open, as a real stdio adapter
    /// does — so a stop can be tested end to end on the execution id a
    /// delegation request is actually bound to.
    fn in_flight_narration(&self, h: &ThreadHandle) -> Option<patele_harness::PartialNarration> {
        if let Some(gateway) = self
            .lock_probe
            .lock()
            .ok()
            .and_then(|probe| probe.as_ref().and_then(std::sync::Weak::upgrade))
        {
            // `try_lock` is non-blocking, and dropping the guard it may
            // hand back is all this needs: the answer is whether anybody
            // was holding the mutex while the adapter was being asked.
            self.lock_was_free
                .store(gateway.try_lock().is_ok(), Ordering::SeqCst);
        }
        let active = self
            .turn_queues
            .lock()
            .unwrap()
            .get(&h.identity)
            .and_then(|queue| queue.active.clone())?;
        Some(patele_harness::PartialNarration {
            exec_turn_id: Some(active),
            text: "fake: half a migration".to_string(),
            omitted_chars: 0,
        })
    }

    async fn rebuild_tool_surface(
        &self,
        _h: &ThreadHandle,
    ) -> Result<patele_harness::ToolSurfaceRebuild, HarnessError> {
        // Test double: no tool face to rebuild.
        Ok(patele_harness::ToolSurfaceRebuild::RespawnRequired {
            reason: "test double".to_string(),
        })
    }

    fn event_attachment(&self) -> patele_harness::EventAttachment {
        // Scripted test stream: one-shot. Re-attaching would replay
        // the script, which is exactly what `Rebuildable` forbids.
        patele_harness::EventAttachment::OneShot
    }

    fn events(&self, h: &ThreadHandle) -> BoxStream<'static, ThreadEvent> {
        let events = Arc::clone(&self.events);
        let notify = self.notify_for(&h.identity);
        let wanted = h.identity.clone();
        let delay = self.event_delay;
        let status = Arc::clone(&self.status);
        let boundary_status = self.turn_boundary_status.clone();
        let held = Arc::clone(&self.events_held);
        let queues = Arc::clone(&self.turn_queues);
        Box::pin(futures::stream::unfold((), move |_| {
            let events = Arc::clone(&events);
            let notify = Arc::clone(&notify);
            let wanted = wanted.clone();
            let status = Arc::clone(&status);
            let boundary_status = boundary_status.clone();
            let held = Arc::clone(&held);
            let queues = Arc::clone(&queues);
            async move {
                loop {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    // A genuinely busy child: nothing comes out until the
                    // test says so, which is what makes a queue position
                    // assertable rather than a race with the pump.
                    if held.load(Ordering::SeqCst) {
                        notify.notified().await;
                        continue;
                    }
                    let mut guard = events.lock().await;
                    let idx = guard.iter().position(|(thread, _)| thread == &wanted);
                    if let Some(idx) = idx {
                        let (_, evt) = guard.remove(idx).unwrap();
                        if let ThreadEvent::TurnCompleted { turn_id, .. } = &evt {
                            // The boundary reached the reader: the next
                            // queued turn takes over, exactly as a real
                            // adapter's FIFO advances.
                            if let Ok(mut queues) = queues.lock() {
                                if let Some(queue) = queues.get_mut(&wanted) {
                                    if queue.active.as_deref() == Some(turn_id.as_str()) {
                                        queue.active = queue.waiting.pop_front();
                                    }
                                }
                            }
                            if let Some(boundary) = boundary_status {
                                *status.lock().await = boundary;
                            }
                        }
                        return Some((evt, ()));
                    }
                    drop(guard);
                    // Queue is empty; wait for new events rather than
                    // terminating the stream. This matches the behaviour of
                    // a real adapter (which blocks until the child writes)
                    // and prevents a multi-thread runtime race where the pump
                    // polls before `submit_turn` has pushed anything.
                    notify.notified().await;
                }
            }
        }))
    }

    async fn resume_thread(&self, _persistent_id: &str) -> Result<ThreadHandle, HarnessError> {
        self.resume_started.fetch_add(1, Ordering::SeqCst);
        if !self.resume_delay.is_zero() {
            tokio::time::sleep(self.resume_delay).await;
        }
        Err(HarnessError::NotImplemented {
            reason: "fake".to_string(),
        })
    }

    async fn close_thread(&self, _h: &ThreadHandle) -> Result<(), HarnessError> {
        self.closes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn running_tasks(&self, h: &ThreadHandle) -> Vec<RunningTask> {
        if self
            .panic_running_tasks_for
            .lock()
            .unwrap()
            .contains(&h.identity)
        {
            panic!("fake running_tasks panicked for {}", h.identity);
        }
        self.running_tasks.lock().await.clone()
    }

    async fn recover_unobserved_turn(
        &self,
        ctx: &patele_harness::UnobservedTurnCtx,
    ) -> Option<patele_harness::RecoveredTurn> {
        self.recovered_for.lock().unwrap().push(ctx.sid.clone());
        if self.panic_recover_for.lock().unwrap().contains(&ctx.sid) {
            panic!("fake recover panicked for {}", ctx.sid);
        }
        None
    }

    async fn handle_directive(
        &self,
        h: &ThreadHandle,
        d: Directive,
    ) -> Result<DirectiveOutcome, HarnessError> {
        self.directives
            .lock()
            .await
            .push((h.identity.clone(), d.clone()));
        if let Some(outcome) = self.directive_script.lock().await.pop_front() {
            return Ok(outcome);
        }
        Ok(DirectiveOutcome::Done {
            receipt: format!("{} directive: {}", h.identity, d.name),
        })
    }

    async fn thread_status(&self, _h: &ThreadHandle) -> Result<ThreadStatus, HarnessError> {
        Ok(self.status.lock().await.clone())
    }

    async fn interrupt_turn(&self, h: &ThreadHandle) -> Result<(), HarnessError> {
        // Record the interrupt; the session is NOT destroyed (the gateway
        // keeps the record), so this just notes the turn-stop was driven.
        self.interrupts.lock().await.push(h.identity.clone());
        Ok(())
    }

    fn thread_is_live(&self, _h: &ThreadHandle) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    async fn set_session_title(
        &self,
        target: &SessionTitleTarget,
        title: &str,
    ) -> Result<TitleSync, HarnessError> {
        self.title_pushes.lock().await.push((
            target.sid.clone(),
            title.to_string(),
            target.thread.is_some(),
        ));
        Ok(if self.title_surface {
            TitleSync::Pushed
        } else {
            TitleSync::Unsupported
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paneless_turn_start_refreshes_last_active_before_delayed_completion() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(
        FakeAdapter::new_with_event_delay(AgentVendor::Pi, std::time::Duration::from_millis(250))
            .with_turn_started()
            .with_turn_boundary(),
    );
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let mut meta = read_session_meta(tmp.path(), &sid).unwrap();
    let spawn_last_active = "2000-01-01T00:00:00Z".to_string();
    meta.last_active.clone_from(&spawn_last_active);
    write_session_meta(tmp.path(), &meta).unwrap();

    gateway
        .submit_to_sid(&sid, "long repository task".into())
        .await
        .unwrap();
    for _ in 0..100 {
        let started_seen = gateway
            .sessions
            .get(&sid)
            .is_some_and(|session| session.activity_events.load(Ordering::SeqCst) > 0);
        if started_seen {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        gateway
            .sessions
            .get(&sid)
            .is_some_and(|session| session.activity_events.load(Ordering::SeqCst) > 0),
        "fake vendor must emit TurnStarted before its delayed answer"
    );
    // Let the pump finish the TurnStarted branch, while the next fake event
    // remains delayed well beyond this read.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let during_turn = read_session_meta(tmp.path(), &sid).unwrap();
    assert_ne!(
        during_turn.last_active, spawn_last_active,
        "TurnStarted must refresh persisted last_active before completion"
    );
    assert!(
        gateway.session_turn_in_flight(&sid),
        "the delayed vendor turn must still be running at this checkpoint"
    );
}

#[tokio::test]
async fn gateway_plain_message_submits_to_current_session_and_echoes() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    let created = gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    assert_eq!(created, vec!["created session s1\n↓ 查看状态 → /status"]);

    let replies = gateway
        .handle_text("mock", "chat-1", "alice", "hi")
        .await
        .unwrap();
    assert_eq!(replies, vec!["alpha-reviewer-s1 echo: hi"]);
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        fake.submissions.lock().await.as_slice(),
        &[("alpha-reviewer-s1".to_string(), "hi".to_string())]
    );
}

#[tokio::test]
async fn mid_turn_inject_preserves_original_working_start() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;

    // This sink-less fake emits an answer but no TurnCompleted boundary,
    // leaving the first vendor turn marked in flight for the steer below.
    // Both messages are a HUMAN's (`User` origin): a steer is something a
    // person does to work they are watching.
    gateway
        .submit_to_sid_with_origin(&sid, "first".into(), TurnOrigin::User)
        .await
        .unwrap();
    let first_started = gateway.sessions[&sid]
        .turn_started_at
        .lock()
        .unwrap()
        .expect("first turn start");
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    gateway
        .submit_to_sid_with_origin(&sid, "steer".into(), TurnOrigin::User)
        .await
        .unwrap();
    let after_steer = gateway.sessions[&sid]
        .turn_started_at
        .lock()
        .unwrap()
        .expect("turn remains active");
    assert_eq!(after_steer, first_started, "Inject must not reset elapsed");
    assert!(
        gateway.sessions[&sid]
            .steered_this_turn
            .load(Ordering::SeqCst),
        "same-turn submit is recorded as steered"
    );
    assert_eq!(
        fake.routings.lock().await.as_slice(),
        &[TurnRouting::Inject, TurnRouting::Inject],
        "a human's message is explicitly routed Inject every time"
    );
}

/// GitHub #197 (D) — routing is a DISPATCHER's choice; the notifier's door
/// takes no argument for it. Whatever a parent asks for on its own tasks,
/// a patele-authored completion notification takes the default channel, a
/// steer — the same one a human's message takes (GitHub #220).
#[tokio::test]
async fn the_notifier_door_steers_whatever_dispatchers_may_ask_for() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));

    // A dispatcher steering a busy child — the new default.
    Gateway::submit_to_sid_receipt_shared(
        Arc::clone(&gateway),
        &sid,
        "the task".into(),
        TurnRouting::Inject,
        None,
        GatewayDeadline::start(),
    )
    .await
    .unwrap();
    // The notifier's own door takes no routing argument at all.
    Gateway::submit_to_sid_shared(
        Arc::clone(&gateway),
        &sid,
        "s7 done · claude · turn 1\nok".into(),
        GatewayDeadline::start(),
    )
    .await
    .unwrap();

    assert_eq!(
        fake.routings.lock().await.as_slice(),
        &[TurnRouting::Inject, TurnRouting::Inject],
        "a dispatch steers by default, and so does a completion notification"
    );
}

/// GitHub #220 — a patele-authored turn (a delegation completion
/// notification) reaching a busy session is a steer, exactly like a
/// human's message: it JOINS the running turn instead of waiting for that
/// turn to end. The gateway treats it as every steer: the steer flag is
/// set and the running turn keeps its start.
#[tokio::test]
async fn internal_turns_join_a_busy_session_as_a_steer() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;

    let asked = gateway
        .submit_to_sid_with_origin(&sid, "human asks".into(), TurnOrigin::User)
        .await
        .unwrap();
    let started = gateway.sessions[&sid]
        .turn_started_at
        .lock()
        .unwrap()
        .expect("turn in flight");
    // `submit_to_sid` is the A2A / notifier path: Internal origin.
    let notified = gateway
        .submit_to_sid(&sid, "s7 done · claude · turn 1\nok".into())
        .await
        .unwrap();

    assert_eq!(
        fake.routings.lock().await.as_slice(),
        &[TurnRouting::Inject, TurnRouting::Inject],
        "human = Inject, patele-authored = Inject"
    );
    assert_eq!(
        notified, asked,
        "the notification joined the running turn (Injected), not a turn of its own"
    );
    assert!(
        gateway.sessions[&sid]
            .steered_this_turn
            .load(Ordering::SeqCst),
        "a notification joined mid-turn is a steer"
    );
    assert_eq!(
        *gateway.sessions[&sid].turn_started_at.lock().unwrap(),
        Some(started),
        "the running turn keeps its start"
    );
}

#[tokio::test]
async fn started_submission_refreshes_stale_working_start() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;

    let stale = Instant::now() - std::time::Duration::from_secs(90);
    *gateway.sessions[&sid].turn_started_at.lock().unwrap() = Some(stale);

    // The fake has no active adapter submission, so despite the stale
    // Gateway marker it honestly reports this accepted message as Started.
    gateway
        .submit_to_sid(&sid, "after resume".into())
        .await
        .unwrap();
    let refreshed = gateway.sessions[&sid]
        .turn_started_at
        .lock()
        .unwrap()
        .expect("new turn remains in flight");
    assert!(
        refreshed > stale + std::time::Duration::from_secs(60),
        "Started disposition must replace stale turn_started_at"
    );
}

#[tokio::test]
async fn degraded_inject_is_reported_as_queue_not_steer() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::default().with_inject_degraded_to_queue());
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;

    gateway
        .submit_to_sid_with_origin(&sid, "first".into(), TurnOrigin::User)
        .await
        .unwrap();
    gateway
        .submit_to_sid_with_origin(&sid, "queued".into(), TurnOrigin::User)
        .await
        .unwrap();
    assert!(
        !gateway.sessions[&sid]
            .steered_this_turn
            .load(Ordering::SeqCst),
        "adapter-reported Queue must roll back provisional steer state"
    );
}

#[tokio::test]
async fn canonical_turn_started_reopens_working_window_for_queued_turn() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let identity = gateway.sessions[&sid].thread.identity.clone();
    *gateway.sessions[&sid].turn_started_at.lock().unwrap() = None;
    fake.events.lock().await.push_back((
        identity.clone(),
        ThreadEvent::TurnStarted {
            turn_id: "queued-2".into(),
            opening: patele_harness::TurnOpening::Submitted,
        },
    ));
    fake.wake(&identity);

    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if gateway.session_turn_in_flight(&sid) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event pump stamps queued TurnStarted");
}

/// A QUEUED submission is waiting, not silent. Arming the silence watchdog
/// on it produces a "turn went silent — /stop the session" warning for a
/// turn that never started, blaming it for its predecessor's silence (the
/// s172 shape: pi ACP parks a mid-turn message in FIFO, and the queued
/// turn got a stall warning 5m later while the real turn was still running).
/// The pump's canonical `TurnStarted` is the authority instead.
#[tokio::test]
async fn queued_submission_never_arms_the_watchdog_but_its_turn_start_does() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::default().with_inject_degraded_to_queue());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let identity = gateway.sessions[&sid].thread.identity.clone();

    // A running turn IS armed — that is the watchdog's real job.
    gateway.submit_to_sid(&sid, "first".into()).await.unwrap();
    assert!(
        gateway.sessions[&sid]
            .watched_turn
            .lock()
            .unwrap()
            .is_some(),
        "a Started submission must be watched"
    );

    // Clear the arm the way the watchdog does once it has warned, then let
    // a second message degrade to FIFO behind the active turn.
    *gateway.sessions[&sid].watched_turn.lock().unwrap() = None;
    gateway.submit_to_sid(&sid, "queued".into()).await.unwrap();
    assert_eq!(
        fake.routings.lock().await.len(),
        2,
        "both messages reached the adapter"
    );
    assert!(
        gateway.sessions[&sid]
            .watched_turn
            .lock()
            .unwrap()
            .is_none(),
        "a queued turn has not started and must not be watched for silence"
    );

    // …and when it really starts, the pump arms it by its own turn id.
    fake.events.lock().await.push_back((
        identity.clone(),
        ThreadEvent::TurnStarted {
            turn_id: "queued-2".into(),
            opening: patele_harness::TurnOpening::Submitted,
        },
    ));
    fake.wake(&identity);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let armed = gateway.sessions[&sid].watched_turn.lock().unwrap().clone();
            if let Some((turn_id, _)) = armed {
                assert_eq!(turn_id, "queued-2");
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("canonical TurnStarted arms the watchdog for the turn that began");
}

/// V0.8.6 W5b — the resource-API spine: create a session via
/// `create_session_api`, see it in `session_views`, submit a turn by
/// `sid` (the sink-less drain returns the fake echo), then `stop_session`
/// removes it. Confirms the web layer can drive a session purely by id.
#[tokio::test]
async fn gateway_resource_api_create_view_submit_stop() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    // Create by API → s1, tracked, role/vendor/project as supplied.
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(sid, "s1");

    let views = gateway.session_views();
    assert_eq!(views.len(), 1);
    let v = &views[0];
    assert_eq!(v.sid, "s1");
    assert_eq!(v.project, "alpha");
    assert_eq!(v.role, "reviewer");
    assert_eq!(v.vendor, "pi", "vendor is stringified for the wire");
    assert_eq!(v.status, "live");
    assert!(
        v.current,
        "the API session is current for its synthetic web chat"
    );

    // Submit by sid → sink-less drain returns the fake's echo; the
    // adapter recorded the UserText against the right thread.
    let turn = gateway.submit_to_sid("s1", "hello".into()).await.unwrap();
    assert!(turn.starts_with("turn-alpha-reviewer-s1"));
    assert_eq!(
        fake.submissions.lock().await.as_slice(),
        &[("alpha-reviewer-s1".to_string(), "hello".to_string())]
    );

    // Submit to an unknown sid is an error (→ 404 at the API edge).
    assert!(gateway.submit_to_sid("s99", "x".into()).await.is_err());

    // Stop by sid → session gone from the live map, view list empty, and
    // the decision is durable (`meta.stopped_at`) so no resume path brings
    // it back. Idempotent: a second stop is `Ok` (the session IS stopped —
    // 404 is reserved for a sid that does not exist at all).
    gateway.stop_session_detached("s1").await.unwrap();
    assert!(gateway.session_views().is_empty());
    assert_eq!(gateway.session_residency("s1"), Some("stopped"));
    assert!(
        gateway.released_session_views(None).is_empty(),
        "a stopped session is never listed as released"
    );
    gateway.stop_session_detached("s1").await.unwrap();
    assert!(gateway.stop_session_detached("s99").await.is_err());
}

/// v0.9 T2 — plan → spawn → apply round-trip matches the old monolithic
/// resume: same sid, one extra start_thread, child revived, no new session.
#[tokio::test]
async fn resume_dead_session_three_phase_round_trip() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    assert_eq!(sid, "s1");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    fake.live.store(false, Ordering::SeqCst);
    let plan = gateway
        .plan_resume_dead_session(&sid)
        .unwrap()
        .expect("dead child needs a resume plan");
    assert_eq!(plan.session_id, "s1");
    assert_eq!(plan.project, "alpha");
    assert_eq!(plan.role, "reviewer");
    assert!(plan.generation > 0);

    let thread = Gateway::spawn_for_resume_plan(&plan).await.unwrap();
    assert_eq!(fake.starts.load(Ordering::SeqCst), 2);
    assert!(
        fake.live.load(Ordering::SeqCst),
        "start_thread revived live"
    );

    gateway
        .apply_resume_dead_session(plan, thread)
        .await
        .unwrap();
    assert_eq!(gateway.session_views().len(), 1);
    assert_eq!(gateway.session_views()[0].sid, "s1");
    // Apply path does not close (the dead child was already gone).
    assert_eq!(fake.closes.load(Ordering::SeqCst), 0);
}

/// A replacement during the lock-free resume window wins its generation
/// fence. The stale vendor result is closed and never overwrites the newer
/// live handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_replacement_discards_stale_resume_without_touching_newer_entry() {
    let tmp = tempfile::TempDir::new().unwrap();
    let barrier = Arc::new(TestStartBarrier::default());
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_start_barrier(Arc::clone(&barrier)));
    let mut gw = Gateway::new(fake.clone(), "alpha", tmp.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(tx);

    let sid = gw
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    assert_eq!(sid, "s1");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    // Child dies; the controlled barrier holds the replacement spawn in
    // the phase-2 window with no gateway lock.
    fake.live.store(false, Ordering::SeqCst);
    barrier.arm();
    let gateway = Arc::new(tokio::sync::Mutex::new(gw));

    let gw_a = Arc::clone(&gateway);
    let sid_a = sid.clone();
    let resume_task =
        tokio::spawn(async move { Gateway::resume_dead_session_shared(gw_a, &sid_a).await });

    barrier.wait_until_entered(1).await;

    // Model an eviction/replacement installing a newer live entry while
    // the old resume result is still blocked at the vendor.
    let newer_generation = {
        let mut guard = gateway.lock().await;
        let generation = guard.next_live_generation();
        let current = guard.sessions.get_mut(&sid).unwrap();
        current.generation = generation;
        current.thread.identity = "newer-live-thread".to_string();
        generation
    };
    barrier.release_all();

    let resume_join = tokio::time::timeout(std::time::Duration::from_secs(5), resume_task)
        .await
        .expect("resume task must not hang");
    let resume_result = resume_join.expect("resume task must not panic");
    let error = resume_result.expect_err("stale resume must lose the generation fence");
    assert_eq!(
        error
            .downcast_ref::<GatewayRequestError>()
            .map(GatewayRequestError::error_code),
        Some("session_generation_conflict")
    );
    let guard = gateway.lock().await;
    let current = guard.sessions.get(&sid).expect("newer entry remains live");
    assert_eq!(current.generation, newer_generation);
    assert_eq!(current.thread.identity, "newer-live-thread");
    drop(guard);
    // The close is fire-and-forget BY DESIGN: `apply_resume_dead_session`
    // detaches it with `tokio::spawn` and returns the conflict error
    // without awaiting it. Sampling the counter the instant that error
    // arrives is therefore a pure scheduling race — poll it to the same
    // expected value instead, bounded so a genuine regression still fails.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fake.closes.load(Ordering::SeqCst) < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the discarded vendor result must be closed, got {} closes",
            fake.closes.load(Ordering::SeqCst)
        )
    });
}

/// A cold resume on one sid must not freeze a different live sid or the
/// fleet snapshot while its vendor handshake is deliberately blocked.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn blocked_cold_resume_does_not_freeze_other_turn_or_status_snapshot() {
    let tmp = tempfile::TempDir::new().unwrap();
    let barrier = Arc::new(TestStartBarrier::default());
    let adapters: Arc<std::sync::Mutex<Vec<Arc<FakeAdapter>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory: crate::daemon::AdapterFactory = {
        let barrier = Arc::clone(&barrier);
        let adapters = Arc::clone(&adapters);
        Arc::new(move |vendor, _| {
            let adapter =
                Arc::new(FakeAdapter::new(vendor).with_start_barrier(Arc::clone(&barrier)));
            adapters.lock().unwrap().push(Arc::clone(&adapter));
            adapter as Arc<dyn HarnessAdapter + Send + Sync>
        })
    };
    let mut gateway = Gateway::new_with_factory(factory, "alpha", tmp.path());
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(events);
    let sid_a = gateway
        .create_session_api(
            "alpha".into(),
            "slow".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let sid_b = gateway
        .create_session_api(
            "alpha".into(),
            "healthy".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let adapter_a = adapters.lock().unwrap()[0].clone();
    adapter_a.live.store(false, Ordering::SeqCst);
    barrier.arm();
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));

    let slow = {
        let gateway = Arc::clone(&gateway);
        let sid = sid_a.clone();
        tokio::spawn(async move {
            Gateway::submit_to_sid_shared(
                gateway,
                &sid,
                "resume me".into(),
                GatewayDeadline::start(),
            )
            .await
        })
    };
    barrier.wait_until_entered(1).await;

    let healthy_turn = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        Gateway::submit_to_sid_shared(
            Arc::clone(&gateway),
            &sid_b,
            "independent".into(),
            GatewayDeadline::start(),
        ),
    )
    .await
    .expect("turn B completes while turn A is blocked")
    .expect("turn B succeeds");
    assert!(!healthy_turn.is_empty());
    let views = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        gateway.lock().await.session_views()
    })
    .await
    .expect("status snapshot completes while turn A is blocked");
    assert_eq!(views.len(), 2);

    barrier.release_all();
    tokio::time::timeout(std::time::Duration::from_secs(5), slow)
        .await
        .expect("slow resume finishes after release")
        .expect("slow task does not panic")
        .expect("slow resumed turn succeeds");
    Gateway::submit_to_sid_shared(
        Arc::clone(&gateway),
        &sid_b,
        "healthy again".into(),
        GatewayDeadline::start(),
    )
    .await
    .expect("next normal turn remains healthy");
}

/// v0.9 T2 review fix — mixed flavors must not ABBA-deadlock: a shared
/// resume holds the per-sid claim and needs the gateway lock for its
/// plan/apply, while a caller already holding the gateway lock runs the
/// `&mut self` resume (which takes NO claim — the fix). The apply-phase
/// generation check settles the race; both calls return within the
/// timeout and the child ends live with no zombie.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_flavor_resume_does_not_deadlock() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi).with_start_delay(std::time::Duration::from_millis(150)),
    );
    let mut gw = Gateway::new(fake.clone(), "alpha", tmp.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(tx);
    let sid = gw
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
    fake.live.store(false, Ordering::SeqCst);
    let gateway = Arc::new(tokio::sync::Mutex::new(gw));

    // Task A: shared flavor — owns the per-sid claim, spawns slowly.
    let gw_a = Arc::clone(&gateway);
    let sid_a = sid.clone();
    let shared_task =
        tokio::spawn(async move { Gateway::resume_dead_session_shared(gw_a, &sid_a).await });
    for _ in 0..100 {
        if fake.starts.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        fake.starts.load(Ordering::SeqCst) >= 2,
        "shared resume must be mid-spawn before the &mut-self resume runs"
    );

    // Task B: `&mut self` flavor under the gateway lock while A holds the
    // claim. Pre-fix this awaited A's claim while blocking A's apply →
    // ABBA deadlock; post-fix it must return within the timeout.
    let mutself = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        gateway.lock().await.resume_dead_session(&sid).await
    })
    .await
    .expect("&mut-self resume must not deadlock behind the shared claim");
    let shared = tokio::time::timeout(std::time::Duration::from_secs(5), shared_task)
        .await
        .expect("shared resume must not hang")
        .expect("shared resume must not panic");
    assert!(
        mutself.is_ok() || shared.is_ok(),
        "one flavor must win the generation race: mutself={mutself:?} shared={shared:?}"
    );
    let views = gateway.lock().await.session_views();
    assert_eq!(views.len(), 1, "exactly one session, no zombie: {views:?}");
    assert!(
        fake.live.load(Ordering::SeqCst),
        "child must end live after the mixed resumes"
    );
}

/// v0.8.24 Track D — FakeRemoteHostProxy simulates a colocated satellite:
/// online host → create session stamped with host id → one Q&A turn →
/// dead-child resume keeps the same sid/host. Production
/// HttpRemoteHostProxy fails closed instead (see remote_host tests).
#[tokio::test]
async fn remote_fake_host_one_turn_resume_and_host_stamp() {
    use patele_core::host_registry::{now_unix, HostRecord, HostRegistry};
    use patele_core::PatelePaths;

    let tmp = tempfile::TempDir::new().unwrap();
    let patele_root = tmp.path().join(".patele");
    let project_dir = tmp.path().join("projects/alpha");
    std::fs::create_dir_all(&patele_root).unwrap();
    std::fs::create_dir_all(patele_root.join("hosts")).unwrap();
    std::fs::create_dir_all(&project_dir).unwrap();
    let paths = PatelePaths {
        root: patele_root.clone(),
        projects_root: tmp.path().join("projects"),
    };

    let mut reg = HostRegistry::default();
    reg.upsert(HostRecord {
        id: "sat-lab".into(),
        hostname: "sat-lab".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        patele_version: "0.8.24".into(),
        agent_token: "t".into(),
        last_heartbeat_unix: now_unix(),
        agents: vec![],
        // v0.9.0 W3 (G9) — the satellite must report `alpha` registered
        // (last heartbeat) before a remote spawn there is allowed.
        projects: vec![patele_core::HostProjectReport {
            slug: "wire-alpha".into(),
            path: project_dir.display().to_string(),
        }],
        joined_at: chrono::Utc::now().to_rfc3339(),
    });
    reg.save(&patele_core::host_registry::registry_path_in(&patele_root))
        .unwrap();
    patele_core::config::upsert_project(
        &patele_root,
        patele_core::ProjectEntry {
            slug: "alpha".into(),
            path: project_dir.clone(),
            host: "sat-lab".into(),
            remote_slug: Some("wire-alpha".into()),
            remote_path: Some(project_dir.clone()),
            team: "dev".into(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", &project_dir);
    gateway.enable_project_creation(paths);
    let proxy = Arc::new(crate::remote_host::FakeRemoteHostProxy::default());
    gateway.set_remote_host_proxy(proxy.clone());

    let outcome = gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
        )
        .await
        .expect("online fake remote create");
    assert_eq!(outcome.sid, "s1");
    assert_eq!(
        proxy.last_host.lock().unwrap().as_deref(),
        Some("sat-lab"),
        "proxy must be consulted before spawn"
    );

    let views = gateway.session_views();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].host, "sat-lab", "session view stamps host");
    let meta = read_session_meta(&project_dir, "s1").unwrap();
    assert_eq!(meta.host, "sat-lab", "meta.json stamps host");
    assert!(
        !project_dir.join(".claude").exists(),
        "remote data home must not become a vendor working tree"
    );
    assert_eq!(
        meta.trigger.as_deref(),
        Some("web"),
        "web create → trigger=web"
    );

    // One Q&A round.
    let turn = gateway
        .submit_to_sid("s1", "hello-remote".into())
        .await
        .unwrap();
    assert!(turn.starts_with("turn-"), "got {turn}");
    assert_eq!(
        fake.submissions.lock().await.as_slice(),
        &[("alpha-reviewer-s1".to_string(), "hello-remote".to_string())]
    );

    // Stop+resume: dead child + next turn keeps sid and host.
    fake.live.store(false, Ordering::SeqCst);
    gateway
        .submit_to_sid("s1", "after-resume".into())
        .await
        .unwrap();
    assert_eq!(fake.starts.load(Ordering::SeqCst), 2, "resume restarted");
    let views = gateway.session_views();
    assert_eq!(views[0].sid, "s1");
    assert_eq!(views[0].host, "sat-lab", "host attribution survives resume");
    assert_eq!(
        fake.submissions.lock().await.last().map(|p| p.1.as_str()),
        Some("after-resume")
    );

    // A project rebind never moves an existing session. Rebuild/resume
    // fails readable and requires a fresh sid on the new binding.
    let mut config = patele_core::config::load(&patele_root).unwrap();
    let entry = config
        .projects
        .iter_mut()
        .find(|entry| entry.slug == "alpha")
        .unwrap();
    entry.host = patele_core::LOCAL_HOST.to_string();
    entry.remote_slug = None;
    entry.remote_path = None;
    patele_core::config::save(&patele_root, &config).unwrap();
    fake.live.store(false, Ordering::SeqCst);
    let err = gateway
        .plan_resume_dead_session("s1")
        .err()
        .expect("rebind must reject resume planning");
    assert!(
        err.to_string().contains("project host binding changed"),
        "got: {err}"
    );
}

/// v0.9.0 W3 (G10, safety-critical) — a session whose host has gone
/// OFFLINE since it was created must NEVER be silently respawned on
/// the main daemon: every rebuild path re-gates the host right before
/// its spawn and fails readable instead. Covers BOTH funnels: the
/// cold-start trio (`plan_session_rebuild` → `spawn_for_plan`, shared
/// by `rebuild_session_from_meta` / `resume_restored_sessions[_shared]`)
/// and dead-child resume (`plan_resume_dead_session` →
/// `spawn_for_resume_plan`). In both cases the local `FakeAdapter` must
/// NEVER be invoked again once offline (`starts` stays pinned at 1).
#[tokio::test]
async fn remote_session_never_respawns_locally_when_host_offline() {
    use patele_core::host_registry::{now_unix, HostRecord, HostRegistry};
    use patele_core::PatelePaths;

    let tmp = tempfile::TempDir::new().unwrap();
    let patele_root = tmp.path().join(".patele");
    let project_dir = tmp.path().join("projects/alpha");
    std::fs::create_dir_all(&patele_root).unwrap();
    std::fs::create_dir_all(patele_root.join("hosts")).unwrap();
    std::fs::create_dir_all(&project_dir).unwrap();
    let paths = PatelePaths {
        root: patele_root.clone(),
        projects_root: tmp.path().join("projects"),
    };
    let reg_path = patele_core::host_registry::registry_path_in(&patele_root);

    let mut reg = HostRegistry::default();
    reg.upsert(HostRecord {
        id: "sat-lab".into(),
        hostname: "sat-lab".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        patele_version: "0.9.0".into(),
        agent_token: "t".into(),
        last_heartbeat_unix: now_unix(),
        agents: vec![],
        projects: vec![patele_core::HostProjectReport {
            slug: "wire-alpha".into(),
            path: project_dir.display().to_string(),
        }],
        joined_at: chrono::Utc::now().to_rfc3339(),
    });
    reg.save(&reg_path).unwrap();
    patele_core::config::upsert_project(
        &patele_root,
        patele_core::ProjectEntry {
            slug: "alpha".into(),
            path: project_dir.clone(),
            host: "sat-lab".into(),
            remote_slug: Some("wire-alpha".into()),
            remote_path: Some(project_dir.clone()),
            team: "dev".into(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", &project_dir);
    gateway.enable_project_creation(paths);
    let proxy = Arc::new(crate::remote_host::FakeRemoteHostProxy::default());
    gateway.set_remote_host_proxy(proxy.clone());

    let outcome = gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
        )
        .await
        .expect("online create");
    let sid = outcome.sid.clone();
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    // Satellite goes offline (crashed / lost network / never sent
    // another heartbeat within the TTL).
    let mut reg2 = HostRegistry::load(&reg_path).unwrap();
    reg2.get_mut("sat-lab").unwrap().last_heartbeat_unix = now_unix().saturating_sub(10_000);
    reg2.save(&reg_path).unwrap();

    // Path A: cold-start rebuild.
    let (slug, cwd, meta) = gateway.find_meta_for_sid(&sid).unwrap();
    assert_eq!(meta.host, "sat-lab");
    let reply_to = ChatKey::new("web", "web-api", "web-api");
    let plan = gateway
        .plan_session_rebuild(&slug, cwd.clone(), &meta, &reply_to)
        .unwrap();
    let err = Gateway::spawn_for_plan(&plan).await.unwrap_err();
    assert!(err.to_string().contains("offline"), "got: {err}");
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        1,
        "cold-start rebuild must NOT spawn the adapter locally when offline"
    );

    // Path B: dead-child resume.
    fake.live.store(false, Ordering::SeqCst);
    let resume_plan = gateway
        .plan_resume_dead_session(&sid)
        .unwrap()
        .expect("session is dead -> plan expected");
    let err2 = Gateway::spawn_for_resume_plan(&resume_plan)
        .await
        .unwrap_err();
    assert!(err2.to_string().contains("offline"), "got: {err2}");
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        1,
        "dead-child resume must NOT spawn the adapter locally when offline"
    );
}

/// v0.8.24 F5 — web API spawn writes `trigger=web` on meta.json.
#[tokio::test]
async fn web_create_session_meta_records_trigger_web() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "cto".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let meta = read_session_meta(tmp.path(), &sid).unwrap();
    assert_eq!(meta.trigger.as_deref(), Some("web"));
}

/// v0.8.24 F5 — when `thread_is_live` is false, `submit_resolved` must
/// **enqueue** the user text (production path calls `enqueue_pending_turn`)
/// before resume, then drain FIFO after the child is live. Pre-seeded
/// pending turns + the just-enqueued one both land, in order.
#[tokio::test]
async fn submit_while_not_live_enqueues_then_drains_fifo() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(sid, "s1");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    // Cold-start queue already has one turn (e.g. concurrent web POST
    // while the child was still spawning).
    crate::pending_turns::enqueue_pending_turn(
        tmp.path(),
        &sid,
        "queued-first",
        Some("web".into()),
        false,
        TurnIntent::from_origin(TurnOrigin::User).pending(),
        None,
    )
    .unwrap();
    assert_eq!(
        crate::pending_turns::pending_turn_count(tmp.path(), &sid),
        1
    );

    // Child dies; next user turn must enqueue (not drop) then revive + drain.
    fake.live.store(false, Ordering::SeqCst);
    let turn = gateway
        .submit_to_sid(&sid, "queued-second".into())
        .await
        .unwrap();
    assert!(
        turn.starts_with("turn-alpha-reviewer-s1"),
        "drain surfaces the real turn id, got {turn}"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "resume re-started the dead child"
    );
    assert!(fake.live.load(Ordering::SeqCst));
    assert_eq!(
        crate::pending_turns::pending_turn_count(tmp.path(), &sid),
        0,
        "queue drained after live"
    );
    assert_eq!(
        fake.submissions.lock().await.as_slice(),
        &[
            ("alpha-reviewer-s1".to_string(), "queued-first".to_string()),
            ("alpha-reviewer-s1".to_string(), "queued-second".to_string()),
        ],
        "FIFO: pre-queued then just-enqueued"
    );
}

/// Dead-child recovery on the TURN path (reactive): when a session's child
/// has exited out from under the held handle, `submit_turn` returns the
/// recoverable `HarnessError::ThreadDied`, and the gateway transparently
/// resumes-by-session-id (re-`start_thread`, SAME sid) and RETRIES once —
/// the turn lands instead of failing "stream-json writer closed". The turn
/// was never delivered on a ThreadDied, so the single retry can't
/// double-submit. Killed twice to prove it's repeatable, not a one-shot, and
/// that a LIVE session never re-spawns (3 starts for 3 deaths — no spurious
/// resume on the healthy first turn).
///
/// With v0.8.24 F5, a known-dead child (`thread_is_live` false) takes the
/// enqueue→resume→drain path (same end state: turn lands, sid stable).
#[tokio::test]
async fn gateway_resumes_dead_session_on_next_turn() {
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi)
            .with_turn_started()
            .with_turn_boundary()
            .with_turn_boundary_status(ThreadStatus {
                context: Some(patele_harness::ContextUsage::known(
                    19,
                    100,
                    patele_harness::ContextSource::Reported,
                )),
                ..Default::default()
            }),
    );
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let (tx, _sink) = tokio::sync::mpsc::unbounded_channel();
    gateway.set_event_sink(tx);
    let mut events = gateway.subscribe_events();

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(sid, "s1");

    // First turn lands on the freshly-spawned child (one start_thread).
    gateway.submit_to_sid("s1", "first".into()).await.unwrap();
    assert_eq!(
        recv_answer(&mut events)
            .await
            .status
            .as_ref()
            .map(|status| status.turn),
        Some(1)
    );
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    // The child dies out from under the handle.
    fake.live.store(false, Ordering::SeqCst);

    // The next turn self-heals — resume (a 2nd start_thread) + submit, SAME
    // sid, single session (NOT a fresh `/new`).
    let turn = gateway.submit_to_sid("s1", "second".into()).await.unwrap();
    assert!(
        turn.starts_with("turn-alpha-reviewer-s1"),
        "resume keeps the sid stable: {turn}"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "dead child resumed in place (start_thread called again)"
    );
    assert!(
        fake.live.load(Ordering::SeqCst),
        "the resume revived the child"
    );
    assert_eq!(
        recv_answer(&mut events)
            .await
            .status
            .as_ref()
            .map(|status| status.turn),
        Some(2),
        "resume turn ordinal follows durable user rows regardless of pump scheduling"
    );
    assert_eq!(gateway.session_views().len(), 1, "still one session");
    assert_eq!(gateway.session_views()[0].sid, "s1");

    // Repeatable: kill it again, drive another turn — a 3rd start_thread.
    fake.live.store(false, Ordering::SeqCst);
    gateway.submit_to_sid("s1", "third".into()).await.unwrap();
    assert_eq!(
        recv_answer(&mut events)
            .await
            .status
            .as_ref()
            .map(|status| status.turn),
        Some(3)
    );
    assert_eq!(fake.starts.load(Ordering::SeqCst), 3, "resumed again");

    // Every turn reached the adapter against the stable identity (and a
    // LIVE session never re-spawns — exactly 3 starts for 3 deaths, no
    // spurious resumes on the healthy first turn).
    assert_eq!(
        fake.submissions.lock().await.as_slice(),
        &[
            ("alpha-reviewer-s1".to_string(), "first".to_string()),
            ("alpha-reviewer-s1".to_string(), "second".to_string()),
            ("alpha-reviewer-s1".to_string(), "third".to_string()),
        ]
    );
}

/// Dead-child recovery on the DIRECTIVE path (proactive): a `/command` is
/// NOT blindly retried (it may have side effects), so the gateway
/// PROBES `thread_is_live` and resumes-by-sid BEFORE dispatching. A `/model`
/// to a dead session therefore re-spawns (a 2nd start_thread) and the
/// directive reaches the live thread, rather than failing on the corpse.
#[tokio::test]
async fn gateway_resumes_dead_session_before_directive() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(sid, "s1");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    // The child dies; the next message is a directive, not a turn.
    fake.live.store(false, Ordering::SeqCst);
    let receipt = gateway
        .submit_to_sid("s1", "/model opus-x".into())
        .await
        .unwrap();
    assert_eq!(receipt, "directive:s1");

    // The probe resumed the dead child (2nd start_thread) and the directive
    // reached the resumed thread (recorded against the stable identity).
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "directive probe resumed the dead child before dispatch"
    );
    assert!(fake.live.load(Ordering::SeqCst), "resume revived the child");
    let directives = fake.directives.lock().await;
    assert_eq!(directives.len(), 1);
    assert_eq!(directives[0].0, "alpha-reviewer-s1");
    assert_eq!(directives[0].1.name, "model");
}

/// `/interrupt` stops the running turn WITHOUT destroying the session — the
/// contrast with `/stop`. It (1) calls the adapter's `interrupt_turn`, (2)
/// LEAVES the session in the gateway map (so a follow-up `/model` etc. still
/// drives the same context — the whole point), and (3) enforces the
/// own-session ACL (a foreign chat can't interrupt). Bare `/interrupt`
/// targets the chat's CURRENT session.
#[tokio::test]
async fn gateway_interrupt_stops_turn_but_keeps_session_and_is_own_only() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    // chat-1 creates a session (its current).
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    // Explicit `/interrupt s1` → receipt names the session, the adapter's
    // interrupt was called, and the session STILL EXISTS (contrast /stop).
    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "/interrupt s1")
        .await
        .unwrap();
    assert_eq!(reply.len(), 1);
    assert!(
        reply[0].contains("已中断 session s1") && reply[0].contains("会话保留"),
        "interrupt receipt: {:?}",
        reply[0]
    );
    assert_eq!(
        fake.interrupts.lock().await.as_slice(),
        &["alpha-reviewer-s1".to_string()],
        "the adapter's interrupt_turn was invoked once"
    );
    // The session is NOT gone (this is the /stop contrast): it's still
    // listed + addressable, so /model can follow on the same context.
    assert_eq!(gateway.session_views().len(), 1);
    let used = gateway
        .handle_text("mock", "chat-1", "alice", "/use s1")
        .await
        .unwrap();
    assert_eq!(used, vec!["using session s1\n↓ 查看状态 → /status"]);

    // Bare `/interrupt` targets the CURRENT session (s1) — non-destructive,
    // so no explicit sid is required (unlike /stop).
    let bare = gateway
        .handle_text("mock", "chat-1", "alice", "/interrupt")
        .await
        .unwrap();
    assert!(bare[0].contains("已中断 session s1"), "bare: {:?}", bare[0]);
    assert_eq!(
        fake.interrupts.lock().await.len(),
        2,
        "bare interrupt also drove interrupt_turn"
    );

    // Own-only ACL: a DIFFERENT chat cannot interrupt chat-1's session —
    // it reads as unknown (no existence leak), and interrupt_turn is NOT
    // called for it (still 2 total).
    let foreign = gateway
        .handle_text("mock", "chat-2", "bob", "/interrupt s1")
        .await
        .unwrap();
    assert_eq!(
        foreign,
        vec!["unknown session for this chat: s1\n↓ 查看状态 → /status"]
    );
    assert_eq!(
        fake.interrupts.lock().await.len(),
        2,
        "a foreign chat's interrupt must NOT reach the adapter"
    );

    // The web/REST core (`interrupt_session`, ACL applied by the route) also
    // keeps the session: an unknown sid errors so the edge can 404.
    gateway.interrupt_session("s1").await.unwrap();
    assert_eq!(
        gateway.session_views().len(),
        1,
        "still live after core interrupt"
    );
    assert!(gateway.interrupt_session("s99").await.is_err());
}

/// Web-path parity: a `/command` submitted via `submit_to_sid` (the network
/// API leg) is interpreted as a session DIRECTIVE — exactly like the IM
/// `submit_to_current` path — not shipped to the agent as literal text. Its
/// synchronous receipt is delivered over the session's SSE stream as an
/// Answer keyed on `sid`. Regression: `/model …` from the web console used
/// to reach pi verbatim → "/model isn't available in this environment".
#[tokio::test]
async fn submit_to_sid_routes_slash_command_as_directive() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();

    // Subscribe before submitting so the broadcast tee catches the receipt.
    let mut rx = gateway.subscribe_events();

    let receipt_id = gateway
        .submit_to_sid(&sid, "/model opus-x".into())
        .await
        .unwrap();
    // A directive has no turn id — a synthetic marker, never "turn-…".
    assert_eq!(receipt_id, format!("directive:{sid}"));

    // Interpreted as a DIRECTIVE (recorded), NOT a literal turn submission.
    let directives = fake.directives.lock().await;
    assert_eq!(directives.len(), 1);
    assert_eq!(directives[0].1.name, "model");
    assert_eq!(directives[0].1.args, "opus-x");
    drop(directives);
    assert!(
        fake.submissions.lock().await.is_empty(),
        "a /command must not be submitted to the agent as user text"
    );

    // The receipt streams back over the session's SSE (sid-keyed Answer).
    let ev = rx.try_recv().expect("directive receipt emitted to SSE");
    assert_eq!(ev.sid.as_deref(), Some(sid.as_str()));
    assert!(matches!(ev.kind, GatewayEventKind::Answer));
    assert!(
        ev.content.contains("directive: model"),
        "got: {}",
        ev.content
    );
}

/// Three-surface parity: a GATEWAY control command (`/status`) submitted via
/// the web interactive path (`submit_web_sid`) is handled by the gateway
/// control face — NOT shipped to the vendor as literal text (which replied
/// "/status isn't available in this environment"). Its render is delivered
/// over the session's SSE stream as a sid-keyed Answer, like a directive.
#[tokio::test]
async fn submit_web_sid_handles_gateway_status_command() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();

    let mut rx = gateway.subscribe_events();

    // Admin web console: `/status` is a gateway control command.
    let receipt = gateway
        .submit_web_sid(&sid, "/status".into(), "web-api")
        .await
        .unwrap();
    assert_eq!(receipt, format!("command:{sid}"));

    // Never reached the vendor as a turn or a directive.
    assert!(
        fake.submissions.lock().await.is_empty(),
        "a gateway /status must not be submitted to the agent as user text"
    );
    assert!(
        fake.directives.lock().await.is_empty(),
        "/status is a gateway command, not a vendor directive"
    );

    // Rendered back over the session's SSE (sid-keyed Answer).
    let ev = rx.try_recv().expect("status render emitted to SSE");
    assert_eq!(ev.sid.as_deref(), Some(sid.as_str()));
    assert!(matches!(ev.kind, GatewayEventKind::Answer));
}

/// Non-gateway text and vendor directives still route to the vendor through
/// the web path — `submit_web_sid` only intercepts GATEWAY control commands.
#[tokio::test]
async fn submit_web_sid_passes_turns_and_vendor_directives_through() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();

    // Plain text → a real turn to the vendor.
    gateway
        .submit_web_sid(&sid, "hello".into(), "web-api")
        .await
        .unwrap();
    assert_eq!(
        fake.submissions.lock().await.len(),
        1,
        "plain text is a turn to the agent"
    );

    // Vendor directive → recorded as a directive (not a gateway command).
    gateway
        .submit_web_sid(&sid, "/model opus-x".into(), "web-api")
        .await
        .unwrap();
    let directives = fake.directives.lock().await;
    assert_eq!(directives.len(), 1);
    assert_eq!(directives[0].1.name, "model");
}

/// The web step inspector reads what the pump records: a tool's input
/// from its start (an ACP completion repeats none) with its output from the
/// completion, one record per step however often it is re-reported, and a
/// reasoning block's text — each under the `step_id` its activity frame
/// carries.
#[test]
fn the_pump_records_each_finished_step_once_under_its_frame_step_id() {
    use patele_harness::execution::turns_mirror::find_step;
    let dir = tempfile::TempDir::new().unwrap();
    let mut inputs = HashMap::new();
    let mut recorded = HashMap::new();
    let mut feed = |evt: ThreadEvent| {
        let mut activity = crate::progress::activity_for(&evt).expect("a step");
        activity.step_id = format!("n-1-{}", activity.item_id);
        record_finished_step(
            Some(dir.path()),
            "s7",
            &evt,
            &activity,
            &mut inputs,
            &mut recorded,
        );
        activity.step_id
    };
    let tool = |output: Option<&str>, args: serde_json::Value| ThreadItem {
        id: "call-1".into(),
        details: ThreadItemDetails::ToolCall {
            name: "Bash".into(),
            args,
            output: output.map(str::to_string),
        },
    };
    let started = feed(ThreadEvent::ItemStarted {
        item: tool(None, serde_json::json!({"command": "ls"})),
    });
    assert_eq!(
        find_step(dir.path(), "s7", &started).unwrap(),
        None,
        "still running"
    );
    let done = feed(ThreadEvent::ItemCompleted {
        item: tool(Some("a.txt"), serde_json::Value::Null),
    });
    assert_eq!(done, started, "start and completion are one step");
    feed(ThreadEvent::ItemCompleted {
        item: tool(Some("re-reported"), serde_json::Value::Null),
    });
    let step = find_step(dir.path(), "s7", &done)
        .unwrap()
        .expect("recorded");
    assert_eq!(step.kind, "tool_call");
    assert_eq!(step.input.as_deref(), Some("{\n  \"command\": \"ls\"\n}"));
    assert_eq!(
        step.output.as_deref(),
        Some("a.txt"),
        "recorded once, first finish"
    );

    let thought = feed(ThreadEvent::ItemUpdated {
        item: ThreadItem {
            id: "r-1".into(),
            details: ThreadItemDetails::Reasoning("weighing two fixes".into()),
        },
    });
    let step = find_step(dir.path(), "s7", &thought)
        .unwrap()
        .expect("recorded");
    assert_eq!(step.kind, "thinking");
    assert_eq!(step.output.as_deref(), Some("weighing two fixes"));
    // A thought that keeps growing under one item (ACP) is re-recorded;
    // the newest record is the one the inspector reads.
    feed(ThreadEvent::ItemUpdated {
        item: ThreadItem {
            id: "r-1".into(),
            details: ThreadItemDetails::Reasoning("weighing two fixes, picking B".into()),
        },
    });
    let step = find_step(dir.path(), "s7", &thought)
        .unwrap()
        .expect("recorded");
    assert_eq!(
        step.output.as_deref(),
        Some("weighing two fixes, picking B")
    );
}

/// Admin/tenant parity: a tenant's web `/status` gets the SAME gateway
/// control face as the admin's — never queued to the vendor as literal
/// text — and it renders as the tenant's principal, so the admin's
/// session stays out of the tenant's fleet view.
#[tokio::test]
async fn submit_web_sid_gives_a_tenant_the_same_control_face() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let admin_sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let tenant_sid = gateway
        .create_session_api_proto(
            "alpha".into(),
            "writer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "alice".into(),
        )
        .await
        .unwrap();
    let mut rx = gateway.subscribe_events();

    let receipt = gateway
        .submit_web_sid(&tenant_sid, "/status".into(), "alice")
        .await
        .unwrap();
    assert_eq!(receipt, format!("command:{tenant_sid}"));
    assert!(
        fake.submissions.lock().await.is_empty() && fake.directives.lock().await.is_empty(),
        "a tenant's /status is a gateway command, never vendor input"
    );
    let ev = rx.try_recv().expect("status render emitted to SSE");
    assert_eq!(ev.sid.as_deref(), Some(tenant_sid.as_str()));
    assert!(
        ev.content.contains(tenant_sid.as_str()),
        "renders the tenant's own session: {}",
        ev.content
    );
    // The admin's session shares project `alpha`; were it visible, the card
    // would count it as a same-project sibling and point at `/sessions`.
    assert!(
        !ev.content.contains("/sessions"),
        "the admin's {admin_sid} must not reach a tenant's /status: {}",
        ev.content
    );
}

/// v0.8.7 review-fix (R-M1) — `create_session_api` mints a per-session
/// secret, stores it on the session, and injects it into the spawn env so
/// the pane (and its in-pane stdio forwarder) can present it. Two sessions
/// get DIFFERENT secrets.
#[tokio::test]
async fn create_session_mints_unique_secret_and_injects_into_env() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let s1 = gateway
        .create_session_api(
            "alpha".into(),
            "cto".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let s2 = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let sec1 = gateway.sessions.get(s1.as_str()).unwrap().secret.clone();
    let sec2 = gateway.sessions.get(s2.as_str()).unwrap().secret.clone();
    assert_eq!(sec1.len(), 32, "secret is 128-bit hex");
    assert_ne!(sec1, sec2, "each session gets its own secret");
    // The secret reached the spawn env (FakeAdapter records SpawnCtx).
    let envs = fake.spawn_secrets.lock().await;
    assert!(
        envs.contains(&sec1) && envs.contains(&sec2),
        "both minted secrets must have been injected into the spawn ctx: {envs:?}"
    );
}

/// v0.9.0 W1 (F1) — the gate authenticates the `(sid, secret)` PRINCIPAL and
/// returns the resolved [`CallerCtx`] (server-side slug + role). Right
/// principal → Some; wrong/empty secret or an unknown sid → None
/// (fail-closed). Role is NOT part of authorization (audit label only).
#[tokio::test]
async fn verify_session_principal_authenticates_by_sid_and_secret() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "cto".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let secret = gateway.sessions.get(sid.as_str()).unwrap().secret.clone();

    // Correct (sid, secret) principal → CallerCtx with server-side slug+role.
    let ctx = gateway
        .verify_session_principal(sid.as_str(), &secret)
        .expect("principal ok");
    assert_eq!(ctx.sid.as_str(), sid.as_str());
    assert_eq!(ctx.slug, "alpha");
    assert_eq!(ctx.role, "cto");
    // Wrong secret → None.
    assert!(gateway
        .verify_session_principal(sid.as_str(), "deadbeefdeadbeefdeadbeefdeadbeef")
        .is_none());
    // Empty secret → None (fail-closed; never fall-open).
    assert!(gateway.verify_session_principal(sid.as_str(), "").is_none());
    // Unknown sid (even with a real secret) → None.
    assert!(gateway.verify_session_principal("s999", &secret).is_none());
}

/// v0.9.0 W1 (F1) — two sessions can run the SAME role; each mints its own
/// per-session secret. The `(sid, secret)` principal STILL isolates: each
/// secret authenticates ONLY under its OWN sid (resolving to that session's
/// CallerCtx); the same secret presented under the WRONG sid is rejected.
#[tokio::test]
async fn verify_session_principal_isolates_two_same_role_sessions() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let sid1 = gateway
        .create_session_api(
            "alpha".into(),
            "cto".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let sid2 = gateway
        .create_session_api(
            "alpha".into(),
            "cto".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_ne!(sid1, sid2, "two same-role sessions are distinct sids");
    let secret1 = gateway.sessions.get(sid1.as_str()).unwrap().secret.clone();
    let secret2 = gateway.sessions.get(sid2.as_str()).unwrap().secret.clone();
    assert_ne!(secret1, secret2, "each session mints its own secret");

    // Each secret authenticates ONLY under its own sid.
    assert_eq!(
        gateway
            .verify_session_principal(sid1.as_str(), &secret1)
            .unwrap()
            .sid
            .as_str(),
        sid1.as_str()
    );
    assert_eq!(
        gateway
            .verify_session_principal(sid2.as_str(), &secret2)
            .unwrap()
            .sid
            .as_str(),
        sid2.as_str()
    );
    // A secret presented under the WRONG sid → None (principal is per-sid).
    assert!(gateway
        .verify_session_principal(sid1.as_str(), &secret2)
        .is_none());
    assert!(gateway
        .verify_session_principal(sid2.as_str(), &secret1)
        .is_none());
    // Bogus secret → None even though the sid is live.
    assert!(gateway
        .verify_session_principal(sid1.as_str(), "deadbeefdeadbeefdeadbeefdeadbeef")
        .is_none());
}

/// v0.8.8 F1 (acceptance a) — two same-role `create_session_api` calls yield
/// distinct sids, two tracked SessionViews, and INDEPENDENT per-sid turns
/// mirrors (a turn written under sid1 is invisible under sid2). This is the
/// keystone "a chat can run multiple same-role sessions" guarantee.
#[tokio::test]
async fn two_same_role_sessions_have_distinct_sids_and_independent_turns() {
    use patele_harness::execution::turns_mirror::{append_turn, read_all_turns, TurnRecord};
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir.clone());

    let sid1 = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let sid2 = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_ne!(sid1, sid2, "same (project, role) → distinct sids");
    assert_eq!(
        gateway.session_views().len(),
        2,
        "two independent same-role sessions tracked"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "each session spawns its own pane"
    );

    // Per-sid turns mirrors are independent: a turn written under sid1 is
    // not visible under sid2 (BUG-3 root: role-keyed reads bled history).
    let mk = |id: &str, who: &str| TurnRecord {
        exec_turn_id: None,
        turn_id: id.into(),
        ts: chrono::Utc::now(),
        vendor: "claude".into(),
        role: "reviewer".into(),
        user: String::new(),
        assistant: who.into(),
        usage: serde_json::Value::Null,
        status: None,
        tool_calls: vec![],
        attachments: vec![],
        outcome: None,
        error_kind: None,
        error: None,
        conclusion: None,
        continues_exec_turn: None,
    };
    append_turn(&project_dir, &sid1, &mk("t1", "from-sid1")).unwrap();
    append_turn(&project_dir, &sid2, &mk("t2", "from-sid2")).unwrap();

    let turns1 = read_all_turns(&project_dir, &sid1).unwrap();
    let turns2 = read_all_turns(&project_dir, &sid2).unwrap();
    assert_eq!(turns1.len(), 1);
    assert_eq!(turns1[0].assistant, "from-sid1");
    assert_eq!(turns2.len(), 1);
    assert_eq!(turns2[0].assistant, "from-sid2");
}

/// v0.8.10 D6 — same-role sessions must route user turns by sid, not by
/// role/current-session fallback. This is the lowest-level guard for the
/// "two reviewers in one cwd do not cross-talk" notification invariant:
/// each submit hits its own harness thread and each user mirror lands under
/// the addressed sid.
#[tokio::test]
async fn same_role_submit_to_sid_routes_to_each_thread() {
    use patele_harness::execution::turns_mirror::read_all_turns;

    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir.clone());

    let sid1 = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let sid2 = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!((sid1.as_str(), sid2.as_str()), ("s1", "s2"));

    gateway
        .submit_to_sid(&sid1, "first reviewer prompt".into())
        .await
        .unwrap();
    gateway
        .submit_to_sid(&sid2, "second reviewer prompt".into())
        .await
        .unwrap();

    assert_eq!(
        fake.submissions.lock().await.as_slice(),
        &[
            (
                "alpha-reviewer-s1".to_string(),
                "first reviewer prompt".to_string()
            ),
            (
                "alpha-reviewer-s2".to_string(),
                "second reviewer prompt".to_string()
            )
        ],
        "same-role submits must address each sid's own thread"
    );

    let turns1 = read_all_turns(&project_dir, &sid1).unwrap();
    let turns2 = read_all_turns(&project_dir, &sid2).unwrap();
    assert!(
        turns1
            .iter()
            .any(|turn| turn.user == "first reviewer prompt"),
        "sid1 mirror must contain only its prompt: {turns1:?}"
    );
    assert!(
        !turns1
            .iter()
            .any(|turn| turn.user == "second reviewer prompt"),
        "sid1 mirror must not receive sid2 prompt: {turns1:?}"
    );
    assert!(
        turns2
            .iter()
            .any(|turn| turn.user == "second reviewer prompt"),
        "sid2 mirror must contain only its prompt: {turns2:?}"
    );
    assert!(
        !turns2
            .iter()
            .any(|turn| turn.user == "first reviewer prompt"),
        "sid2 mirror must not receive sid1 prompt: {turns2:?}"
    );
}

/// v0.8.8 bug-fix (bug3) — `submit_to_sid` MIRRORS THE USER'S PROMPT to
/// `.patele/chat/<sid>/turns.jsonl`. The event pump records only the
/// assistant side, so without this user-side mirror a session reopened from
/// history (`GET /sessions/{sid}` → `historyToRows`) showed only the agent's
/// replies — the user's own messages "disappeared" on a session switch.
#[tokio::test]
async fn submit_to_sid_mirrors_the_user_prompt() {
    use patele_harness::execution::turns_mirror::read_all_turns;
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    gateway
        .submit_to_sid(&sid, "what does this repo do?".into())
        .await
        .unwrap();

    let turns = read_all_turns(&project_dir, &sid).unwrap();
    assert!(
        turns.iter().any(|t| t.user == "what does this repo do?"),
        "the user's prompt must be persisted to turns.jsonl, got {turns:?}"
    );
}

/// v0.8.19 — the 👀 ack reaction lifecycle. Dispatching an IM turn emits
/// `Reaction{on:true}` on the inbound `message_id` AND records the pending
/// msg_id on the session (so the silent time-to-first-token gap is acked);
/// the detached event pump then emits `Reaction{on:false}` on the turn's
/// FIRST event AND clears the pending (fires exactly once). Both events
/// carry the session's `sid` + the IM channel/chat for routing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn im_turn_adds_then_clears_eyes_reaction() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir);
    // Wire the sink (production path) so the add-reaction is emitted there
    // synchronously and the pump runs (→ clear-reaction). Capture all events.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    // Create an IM session (telegram), then drive a turn with a real inbound
    // message_id (the ack is keyed on it).
    gateway
        .handle_text("telegram", "chat-7", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_message(
            "telegram",
            "chat-7",
            "alice",
            None,
            "tg-555",
            "do a thing",
            &[],
            None,
        )
        .await
        .unwrap();

    // The pending msg_id is recorded the instant the turn is dispatched, and
    // the detached pump TAKEs it on the first event. Collect emitted events
    // (bounded poll) until both the add + clear reactions arrive.
    let mut add: Option<(String, String, bool)> = None;
    let mut clear: Option<(String, String, bool)> = None;
    for _ in 0..200 {
        while let Ok(ev) = rx.try_recv() {
            if let GatewayEventKind::Reaction { message_id, on } = &ev.kind {
                let tuple = (ev.channel.clone(), message_id.clone(), *on);
                if *on {
                    add = Some(tuple);
                } else {
                    clear = Some(tuple);
                }
            }
        }
        if add.is_some() && clear.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let add = add.expect("dispatching an IM turn must emit Reaction{on:true}");
    assert_eq!(add.0, "telegram", "add reaction routes to the IM channel");
    assert_eq!(add.1, "tg-555", "ack reacts to the inbound message_id");
    assert!(add.2, "add => on:true");

    let clear = clear.expect("the turn's first event must emit Reaction{on:false}");
    assert_eq!(clear.0, "telegram");
    assert_eq!(clear.1, "tg-555", "clear targets the same message_id");
    assert!(!clear.2, "clear => on:false");

    // Pending is cleared after the first event fired the clear (fires once).
    let pending = {
        let s = gateway.sessions.values().next().expect("the session");
        s.pending_reaction.lock().unwrap().clone()
    };
    assert!(
        pending.is_none(),
        "pending_reaction must be taken after the first event"
    );
}

/// v0.8.19 — a WEB-driven turn emits NO 👀 reaction (web has its own UI; the
/// gateway add-arm skips `channel == "web"` and the web leg passes an empty
/// message_id). Regression guard so the IM-only ack never leaks to web.
#[tokio::test]
async fn web_turn_emits_no_reaction() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let mut rx = gateway.subscribe_events();
    // Wire a sink too (emit_user_signal prefers it) so we'd SEE a stray
    // reaction if one were emitted; subscribe_events tees the broadcast.
    let (tx, _sink_rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    gateway
        .submit_to_sid(&sid, "do a thing".into())
        .await
        .unwrap();

    // Drain the broadcast tee: not a single Reaction event for a web turn.
    let mut saw_reaction = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev.kind, GatewayEventKind::Reaction { .. }) {
            saw_reaction = true;
        }
    }
    assert!(!saw_reaction, "a web turn must NOT emit a 👀 reaction");
}

/// v0.8.8 F1 (regression — closes the BUG-3 blind spot) — the gateway's
/// live event pump WRITES `.patele/chat/<sid>/turns.jsonl`. Before F1 the
/// ONLY non-test `append_turn` caller was the dead BotSupervisor (never
/// wired by daemon.rs), so the SPA / cto-collect history read by sid found a
/// PERMANENTLY EMPTY file even after the read-side BUG-3 fix. The absence of
/// THIS test is exactly why that root hid. FakeAdapter emits one
/// AgentMessage on submit → assert the row lands under the sid's mirror.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_pump_writes_turns_to_sid_mirror() {
    use patele_harness::execution::turns_mirror::read_all_turns;
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir.clone());
    // The pump only runs (and only writes) when an event sink is wired —
    // mirror the production daemon path.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    // Create a session (spawns the detached pump) and drive one turn; the
    // FakeAdapter enqueues an AgentMessage event the pump will fold + write.
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    gateway
        .submit_to_sid(&sid, "review the diff".into())
        .await
        .unwrap();

    // The pump is a detached task — poll the sid-keyed mirror until the row
    // appears (bounded, so a real failure still fails the test).
    // v0.8.8 bug3 — submit_to_sid mirrors the USER side synchronously; the
    // detached pump then appends the ASSISTANT side. Poll until the
    // assistant record lands (the user record appears first, at submit).
    let mut found = None;
    for _ in 0..100 {
        let turns = read_all_turns(&project_dir, &sid).unwrap_or_default();
        if turns.iter().any(|t| !t.assistant.is_empty()) {
            found = Some(turns);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let turns = found.expect("event pump must mirror the assistant turn to turns.jsonl");
    assert!(
        turns.iter().any(|t| t.user == "review the diff"),
        "the user's prompt is mirrored to turns.jsonl: {turns:?}"
    );
    let assistant = turns
        .iter()
        .find(|t| !t.assistant.is_empty())
        .expect("the pump mirrors the assistant reply");
    assert!(
        assistant.assistant.contains("echo: review the diff"),
        "the mirrored turn carries the assistant reply text: {:?}",
        assistant.assistant
    );
    assert_eq!(assistant.vendor, "pi");
    assert_eq!(
        assistant.role, "reviewer",
        "content-label role on the record"
    );
}

/// v0.8.23 review §3.2-5 (item 2a) — a FOCUSED session's IM answer
/// carries a compact "→ slug/sid (role)" context echo (previously only
/// the out-of-focus case carried any context at all), so a multi-session
/// chat always knows which session just spoke.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_answer_carries_context_echo_for_focused_im_session() {
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi)
            .with_turn_started()
            .with_turn_boundary()
            .with_assistant_messages(3)
            .with_turn_boundary_status(ThreadStatus {
                model: Some("claude-sonnet-4-6".into()),
                context: Some(patele_harness::ContextUsage::known(
                    19,
                    100,
                    patele_harness::ContextSource::Reported,
                )),
                ..Default::default()
            }),
    );
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let mut events = gateway.subscribe_events();
    gateway
        .handle_text("mock", "chat-1", "alice", "hello")
        .await
        .unwrap();

    // #209 — what a short turn said is held to its boundary and goes out
    // FOLDED: one message, every line in order, one status tail.
    let ev = &recv_answer(&mut events).await;
    let order =
        ["checkpoint 1\n\n", "checkpoint 2\n\n", "echo: hello"].map(|line| ev.content.find(line));
    assert!(
        order.iter().all(Option::is_some) && order.is_sorted(),
        "the folded answer carries every message, in order: {}",
        ev.content
    );
    // The echo is the LAST block of the answer. Split it off rather than
    // matching the whole tail: the shared renderer also renders the session
    // TITLE when one exists, and the first message's auto-title is written
    // to meta.json asynchronously — so an `ends_with` on the bare
    // "→ slug/sid (role)" form silently asserts "…and the title write has
    // not landed yet", which is a race, not a contract.
    let (body, echo) = ev
        .content
        .rsplit_once("\n\n")
        .unwrap_or_else(|| panic!("context echo is the trailing block: {:?}", ev.content));
    assert!(
        body.contains("echo: hello"),
        "the reply text precedes the echo: {body:?}"
    );
    // pi is deliberately UNPRICED (pricing.rs), so the cost slot degrades
    // to the humanized token count instead of a `$…` amount.
    assert!(
        echo.starts_with(
            "→ alpha/s1 (reviewer) · pi · claude-sonnet-4-6 · turn 1 · ctx 19% · 1.5k tok"
        ),
        "status line carries post-turn ctx, model, turn, and the unpriced-vendor token count: {echo:?}"
    );
    assert_eq!(
        ev.status
            .as_ref()
            .and_then(|s| s.context.as_ref())
            .and_then(|c| c.pct())
            .map(|p| p.round() as u64),
        Some(19)
    );
    assert_eq!(ev.status.as_ref().and_then(|s| s.tokens_total), Some(1_500));
    assert_eq!(ev.status.as_ref().map(|status| status.turn), Some(1));
    let turns = patele_harness::execution::turns_mirror::read_all_turns(proj.path(), "s1").unwrap();
    let assistant: Vec<_> = turns
        .iter()
        .filter(|turn| !turn.assistant.is_empty())
        .collect();
    assert_eq!(assistant.len(), 1, "one folded row: {assistant:?}");
    assert_eq!(
        assistant[0].status.as_ref().map(|status| status.turn),
        Some(1)
    );
    assert!(
        assistant[0]
            .conclusion
            .as_deref()
            .is_some_and(|conclusion| conclusion.ends_with("echo: hello")
                && !conclusion.contains("checkpoint")),
        "a folded row names its last message as the conclusion: {assistant:?}"
    );
    assert_ne!(assistant[0].usage, serde_json::Value::Null);

    gateway
        .handle_text("mock", "chat-1", "alice", "second")
        .await
        .unwrap();
    let second = recv_answer(&mut events).await;
    assert_eq!(
        second.status.as_ref().map(|status| status.turn),
        Some(2),
        "three assistant messages still count as one vendor turn"
    );
    assert_eq!(
        second.content.matches("\n\n→ ").count(),
        1,
        "one IM status tail per vendor turn: {}",
        second.content
    );
}

/// v0.8.23 review §3.2-5 (item 2a) — a roleless session's echo omits the
/// `(role)` parens. One live session per test (the fake's `events()` now
/// wakes per identity, so this is isolation for its own sake, not a
/// workaround).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_answer_context_echo_omits_role_when_roleless() {
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi)
            .with_turn_started()
            .with_turn_boundary()
            .with_turn_boundary_status(ThreadStatus {
                context: Some(patele_harness::ContextUsage::known(
                    1,
                    10,
                    patele_harness::ContextSource::Reported,
                )),
                ..Default::default()
            }),
    );
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi")
        .await
        .unwrap();
    let mut im_events = gateway.subscribe_events();
    gateway
        .handle_text("mock", "chat-1", "alice", "hi")
        .await
        .unwrap();
    let im_ev = recv_answer(&mut im_events).await;
    // Same title race as the focused case: the echo may carry a trailing
    // 「title」 once the first message's async auto-title lands, so match
    // the trailing block's head rather than the whole tail.
    let (_, echo) = im_ev
        .content
        .rsplit_once("\n\n")
        .unwrap_or_else(|| panic!("context echo is the trailing block: {:?}", im_ev.content));
    assert!(
        echo.starts_with("→ alpha/s1"),
        "roleless echo names slug/sid: {echo:?}"
    );
    assert!(
        !echo.contains('('),
        "roleless echo carries no (role) parens: {echo:?}"
    );
}

/// #242 — drive a tenant session from the tenant's own IM chat, then hand it
/// an INTERNAL line while the human's turn is still running: through the
/// dispatch door with an explicit `routing`, or (`None`) through the
/// delegation notifier's own door, which names no channel. Returns the
/// answer to the human's line and the answer to the internal one, in the
/// shape each reached the delivery sink.
async fn answers_around_an_internal_line_mid_turn(
    routing: Option<TurnRouting>,
) -> (GatewayEvent, GatewayEvent) {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    // Tenant-owned, like excore: an internal turn's owner route is the
    // tenant's web console, never the IM chat the human is typing in.
    seed_owned_project(&paths, "alpha", Some("user:ualice"));
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi)
            .with_turn_started()
            .with_turn_boundary(),
    );
    let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir);
    gateway.enable_project_creation(paths);
    let (tx, mut sink) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let chat = ChatKey::new("telegram@ualice", "chat-1", "chat-1");
    gateway.focus_session(&chat, sid.clone());
    let identity = format!("alpha-reviewer-{sid}");

    // A genuinely busy session: nothing reaches the pump until both lines
    // are in, so the internal one lands while the human's turn runs.
    fake.events_held.store(true, Ordering::SeqCst);
    gateway
        .submit_resolved(
            &chat,
            &sid,
            "",
            "replan every proposal".into(),
            TurnIntent::from_origin(TurnOrigin::User),
            false,
        )
        .await
        .unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    let line = "s9 done · turn 1\nold news".to_string();
    match routing {
        Some(routing) => {
            Gateway::submit_to_sid_receipt_shared(
                Arc::clone(&gateway),
                &sid,
                line,
                routing,
                None,
                GatewayDeadline::start(),
            )
            .await
            .unwrap();
        }
        None => {
            Gateway::submit_to_sid_shared(
                Arc::clone(&gateway),
                &sid,
                line,
                GatewayDeadline::start(),
            )
            .await
            .unwrap();
        }
    }
    fake.events_held.store(false, Ordering::SeqCst);
    fake.wake(&identity);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut human, mut internal) = (None, None);
        loop {
            let event = sink.recv().await.expect("gateway sink remains open");
            if !matches!(event.kind, GatewayEventKind::Answer) {
                continue;
            }
            // The internal answer first: every status line quotes the
            // session's title, which is the human's opening line.
            if event.content.contains("old news") {
                internal = Some(event);
            } else if event.content.contains("replan every proposal") {
                human = Some(event);
            }
            if let (Some(human), Some(internal)) = (&human, &internal) {
                return (human.clone(), internal.clone());
            }
        }
    })
    .await
    .expect("both lines are answered")
}

/// #242 — the production loss, verbatim: s1593 (tenant project, driven from
/// the tenant's Telegram) was answering "replan every proposal" when a
/// child's completion notification arrived mid-turn. The notifier
/// re-pointed the session at the tenant's web console the moment the line
/// was accepted, so the human's answer went to web only — and, being a
/// human's turn, was not mirrored back to IM either. The chat that asked
/// never saw it.
///
/// The notification now JOINS that turn (GitHub #220). Joined, it is not
/// the turn's question, so it re-addresses nothing: the running answer,
/// and whatever the turn says about the notification, stay in the chat
/// that asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notification_injected_mid_turn_leaves_the_running_answer_in_the_chat_that_asked() {
    let (human, internal) = answers_around_an_internal_line_mid_turn(None).await;
    for answer in [&human, &internal] {
        assert_eq!(
            (answer.channel.as_str(), answer.chat_id.as_str()),
            ("telegram@ualice", "chat-1"),
            "the turn that asked keeps its route: {answer:?}"
        );
    }
}

/// #242, the parked shape — an internal task its dispatcher explicitly
/// QUEUED behind a human's running turn does not take the route when it is
/// accepted: the human's answer stays in their chat, and the queued line
/// answers on its own (owner) route only once ITS turn opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_queued_mid_turn_leaves_the_running_answer_in_the_chat_that_asked() {
    let (human, internal) =
        answers_around_an_internal_line_mid_turn(Some(TurnRouting::Queue)).await;
    assert_eq!(
        (human.channel.as_str(), human.chat_id.as_str()),
        ("telegram@ualice", "chat-1"),
        "the human's answer goes back to the chat that asked: {human:?}"
    );
    assert_eq!(
        internal.channel, "web",
        "the queued task's own turn answers on the owner's route: {internal:?}"
    );
}

/// #242, the steer shape — an internal line JOINED into a human's running
/// turn is not that turn's question, so it re-addresses nothing: the
/// human is still owed the answer, in their chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_internal_steer_into_a_humans_turn_leaves_its_answer_in_their_chat() {
    let (human, internal) =
        answers_around_an_internal_line_mid_turn(Some(TurnRouting::Inject)).await;
    for answer in [&human, &internal] {
        assert_eq!(
            (answer.channel.as_str(), answer.chat_id.as_str()),
            ("telegram@ualice", "chat-1"),
            "{answer:?}"
        );
    }
}

/// v0.10.1 (issue #184) — a shared IM thread needs an ADDRESSEE. An answer
/// to a patele-authored turn (a delegation completion notification) from a
/// session that is NOT the chat's focus reaches nobody who asked: the `[sid
/// …]` prefix labelled the second speaker, it never stopped him talking.
/// The record (turns.jsonl) and the SSE fan-out still get it; only the IM
/// leg is dropped — and a human's own question to that same out-of-focus
/// session is answered exactly as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn out_of_focus_internal_answer_stays_out_of_the_im_thread() {
    let tmp = tempfile::TempDir::new().unwrap();
    // A FRESH fake per spawn so each session also gets its own event queue
    // (`FakeAdapter::events_notify` is per-identity, so wakeups no longer
    // cross sessions — see `delegation_gateway`).
    let factory: crate::daemon::AdapterFactory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter::new(vendor).with_turn_boundary())
            as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let mut gateway = Gateway::new_with_factory(factory, "alpha", tmp.path());
    gateway.register_project("alpha", tmp.path());
    let (tx, mut sink) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    let mut broadcast = gateway.subscribe_events();

    // Two independent roots in ONE chat; the human is talking to the second.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi")
        .await
        .unwrap();

    // A completion notification wakes the out-of-focus s1.
    gateway
        .submit_to_sid("s1", "s9 done · turn 1\nanswer".into())
        .await
        .unwrap();
    let seen = recv_answer(&mut broadcast).await;
    assert_eq!(seen.sid.as_deref(), Some("s1"));
    assert!(
        seen.content.starts_with("[s1 alpha pi"),
        "the record keeps the labelled answer: {}",
        seen.content
    );
    let leaked = tokio::time::timeout(std::time::Duration::from_millis(400), async {
        loop {
            let ev = sink.recv().await.expect("sink open");
            if matches!(ev.kind, GatewayEventKind::Answer) {
                return ev;
            }
        }
    })
    .await;
    assert!(
        leaked.is_err(),
        "an out-of-focus answer to an internal turn must not reach the IM thread: {leaked:?}"
    );

    // Same session, same lack of focus — but now a human asked.
    gateway
        .submit_web_sid("s1", "are you still there?".into(), "alice")
        .await
        .unwrap();
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let ev = sink.recv().await.expect("sink open");
            if matches!(ev.kind, GatewayEventKind::Answer) {
                return ev;
            }
        }
    })
    .await
    .expect("a human's question is still answered in the IM thread");
    assert_eq!(delivered.sid.as_deref(), Some("s1"));
    assert!(
        delivered.content.contains("are you still there?"),
        "got: {}",
        delivered.content
    );
}

/// `docs-local/issues/#14①` — the INVERSE of the case above, and the one
/// that silently ate 18 of the owner's replies over two days: the session
/// IS the chat's focus, so v0.10.1's "second speaker" guard must NOT fire.
///
/// The production sequence, verbatim. A chat's focus is written from its
/// INBOUND key (`user_id = <sender>`), but a restart rebuilds the session
/// from `meta.owner` — deliberately `"channel:chat_id"` with no `user_id`
/// (see [`ChatKey::identity`]) — so the session's owner comes back
/// chat-id-shaped. A human turn still lands, because `submit_resolved`
/// points `reply_to` at the chat that actually spoke; the next INTERNAL
/// turn (a delegation completion notification) instead goes through
/// `plan_unlocked_turn`, which resets `reply_to` to the OWNER-shaped key.
/// While the focus map was keyed by the whole `(channel, chat_id,
/// user_id)` triple that key matched no route, so the focused session's
/// answer read as out-of-focus + internal and only its IM leg was dropped
/// — the owner saw the reply on the web console and nothing on Telegram.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn focused_answer_to_an_internal_turn_survives_a_restart_rebuild() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());

    // Day one: the owner opens a session from IM. The focus is written
    // under the SENDER's key; `meta.owner` records only the chat.
    {
        let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi")
            .await
            .unwrap();
        assert_eq!(
            gateway
                .current_session
                .get(&ChatKey::new("mock", "chat-1", "alice")),
            Some("s1".to_string())
        );
    }

    // Day two: the daemon restarted. Routing survives; the session does
    // not (a restart re-spawns nothing) — it is rebuilt on demand.
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha);
    gateway.enable_persistence(tmp.path()).unwrap();
    gateway.reconcile_restored_sessions().await;
    let (tx, mut sink) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    // The owner speaks: this cold-resumes s1 (rebuilding its owner from
    // `meta.owner`, i.e. chat-id-shaped) and is answered normally.
    gateway
        .handle_text("mock", "chat-1", "alice", "still here?")
        .await
        .unwrap();
    assert!(gateway.is_session_live("s1"), "the human's turn revived s1");

    // A child finishes. The completion notification is an INTERNAL turn on
    // the very session this chat is talking to — its answer belongs in the
    // thread.
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    Gateway::submit_to_sid_shared(
        Arc::clone(&gateway),
        "s1",
        "s9 done · turn 1\nanswer".into(),
        GatewayDeadline::start(),
    )
    .await
    .unwrap();

    let delivered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let ev = sink.recv().await.expect("sink open");
            if matches!(ev.kind, GatewayEventKind::Answer) && ev.content.contains("s9 done") {
                return ev;
            }
        }
    })
    .await
    .expect("the FOCUSED session's answer to an internal turn reaches the IM thread");
    assert_eq!(delivered.sid.as_deref(), Some("s1"));
    assert_eq!(delivered.channel, "mock");
    assert!(
        !delivered.content.starts_with("[s1 "),
        "the chat's own focused session is not labelled a second speaker: {}",
        delivered.content
    );
}

/// `docs-local/issues/#14①` through the REAL notifier, not a hand-written
/// submit standing in for one: a `DelegationSignal` goes onto the channel
/// the event pumps publish to, `run_delegation_notifier` gates it on the
/// armed watch and the turn boundary, and `deliver_delegation_signal_shared`
/// plans, submits and commits the notification. Same restart-rebuilt parent
/// as the test above, because that is what makes its `reply_to` owner-shaped
/// — and this is the path that actually lost the owner's replies.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn the_real_notifier_delivers_a_childs_completion_to_the_im_thread() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let factory: crate::daemon::AdapterFactory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter::new(vendor).with_turn_boundary())
            as Arc<dyn HarnessAdapter + Send + Sync>
    });

    // The owner's session, created from IM before the restart.
    {
        let mut gw = Gateway::new_with_factory(Arc::clone(&factory), "alpha", alpha.clone());
        gw.enable_persistence(tmp.path()).unwrap();
        gw.handle_text("mock", "chat-1", "alice", "/new pi")
            .await
            .unwrap();
    }

    let mut gw = Gateway::new_with_factory(factory, "alpha", alpha.clone());
    gw.register_project("alpha", alpha);
    gw.enable_persistence(tmp.path()).unwrap();
    gw.reconcile_restored_sessions().await;
    // Daemon startup order: the notifier sender BEFORE the event sink, so
    // every pump `set_event_sink` spawns captures it.
    let (dtx, drx) = tokio::sync::mpsc::unbounded_channel();
    gw.set_delegation_notifier_tx(dtx.clone());
    let (etx, mut sink) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(etx);
    // The owner speaks: cold-resumes the parent, rebuilding its owner from
    // `meta.owner` (chat-id-shaped, no `user_id`).
    gw.handle_text("mock", "chat-1", "alice", "still here?")
        .await
        .unwrap();
    let child = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let request_id = gw
        .accept_delegation_request(
            &DelegationStoreClaim::for_test(&child),
            "s1",
            patele_harness::NotifyMode::Final,
            Some("the wave".into()),
            patele_harness::TurnRouting::Queue,
            None,
        )
        .expect("the child accepts a request");
    gw.bind_delegation_request_for_test(
        &DelegationStoreClaim::for_test(&child),
        &request_id,
        "x-1",
    );

    let gateway = Arc::new(tokio::sync::Mutex::new(gw));
    tokio::spawn(Gateway::run_delegation_notifier(Arc::clone(&gateway), drx));

    // The child's vendor turn ends — the signal a pump publishes.
    dtx.send(crate::delegation::DelegationPulse::Signal(
        crate::delegation::DelegationSignal {
            child_sid: child.clone(),
            turn_id: format!("{child}-1"),
            exec_turn_id: Some("x-1".into()),
            tail: "wave finished".into(),
            vendor: AgentVendor::Pi,
            host: "local".into(),
            boundary: true,
            vendor_error: false,
            interim_notes: 0,
            covered_turns: vec![format!("{child}-1")],
            context_pct: None,
            turn: 1,
            error_kind: None,
            conclusion: None,
            continuation: patele_harness::TurnContinuation::Settled,
        },
    ))
    .unwrap();

    let delivered = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let ev = sink.recv().await.expect("sink open");
            if matches!(ev.kind, GatewayEventKind::Answer)
                && ev.sid.as_deref() == Some("s1")
                && ev.content.contains(" done · ")
                && ev.content.contains(" · turn 1")
            {
                return ev;
            }
        }
    })
    .await
    .expect("the notifier's completion answer reaches the parent's IM thread");
    assert_eq!(delivered.channel, "mock");
    assert!(
        delivered.content.contains(&child),
        "the notification names the child that finished: {}",
        delivered.content
    );
}

/// `docs-local/issues/#14①` — a `routing.json` written while the focus key
/// was the full triple can hold TWO rows for one chat (the live shape:
/// `{user_id: "339498819"}` beside `{user_id: "cryptorobsu"}`, pointing at
/// different sessions). They collapse onto one route on load, and the
/// survivor is the sid that was RESIDENT at last persist — a stale route
/// must never shadow the session the chat is actually talking to, even
/// when the stale one is the newer session and sorts later in the file.
#[tokio::test]
async fn routing_load_collapses_a_chats_member_keyed_routes_onto_the_live_one() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let chat_shaped = ChatKey::new("telegram", "339498819", "339498819");
    let member_shaped = ChatKey::new("telegram", "339498819", "cryptorobsu");

    // Two real, resumable sessions of that one Telegram chat.
    let fake = Arc::new(FakeAdapter::default());
    {
        let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        for _ in 0..2 {
            gateway
                .handle_text("telegram", "339498819", "cryptorobsu", "/new pi")
                .await
                .unwrap();
        }
    }
    let routing = crate::routing_state_path_in(tmp.path());
    let saved: RoutingState =
        serde_json::from_str(&std::fs::read_to_string(&routing).unwrap()).unwrap();
    std::fs::write(
        &routing,
        serde_json::to_vec(&RoutingState {
            current_project: vec![
                SavedGatewayRoute {
                    chat: chat_shaped.clone(),
                    value: "alpha".into(),
                },
                SavedGatewayRoute {
                    chat: member_shaped.clone(),
                    value: "alpha".into(),
                },
            ],
            current_session: vec![
                // The chat's live session — the LOWER ordinal, so ranking
                // by recency alone would lose it.
                SavedGatewayRoute {
                    chat: member_shaped.clone(),
                    value: "s1".into(),
                },
                SavedGatewayRoute {
                    chat: chat_shaped.clone(),
                    value: "s2".into(),
                },
            ],
            live_sids: vec!["s1".into()],
            ..saved
        })
        .unwrap(),
    )
    .unwrap();

    let mut gateway = Gateway::new(fake, "alpha", alpha);
    gateway.enable_persistence(tmp.path()).unwrap();

    assert_eq!(
        gateway.current_session.values(),
        vec!["s1".to_string()],
        "one chat keeps exactly one session route, and it is the live one"
    );
    assert_eq!(
        gateway.current_project.values(),
        vec!["alpha".to_string()],
        "…and exactly one project route"
    );
    // Whoever speaks in that chat now resolves to the same session.
    for who in ["339498819", "cryptorobsu", "a-new-member"] {
        assert_eq!(
            gateway
                .current_session
                .get(&ChatKey::new("telegram", "339498819", who)),
            Some("s1".to_string()),
            "the focus belongs to the chat, not to {who}"
        );
    }
}

/// The collapse must not pick a route the very next prune would delete.
/// Ranking by "live at last persist, then newest sid" alone would take the
/// STOPPED `s9` here — it is both in `live_sids` and the higher ordinal —
/// leaving `drop_dead_session_routes` to drop it moments later and the
/// chat with no focus at all, though a perfectly good route sat beside it.
/// So candidates are filtered by the same predicate that prunes, first.
#[tokio::test]
async fn routing_load_never_collapses_onto_a_route_it_would_immediately_drop() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();

    // Two real sessions in the chat's project; the higher-numbered one is
    // explicitly stopped, so no chat may still address it.
    let fake = Arc::new(FakeAdapter::default());
    {
        let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi")
            .await
            .unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi")
            .await
            .unwrap();
        gateway.stop_session_detached("s2").await.unwrap();
    }
    let routing = crate::routing_state_path_in(tmp.path());
    let saved: RoutingState =
        serde_json::from_str(&std::fs::read_to_string(&routing).unwrap()).unwrap();
    std::fs::write(
        &routing,
        serde_json::to_vec(&RoutingState {
            current_session: vec![
                SavedGatewayRoute {
                    chat: ChatKey::new("mock", "chat-1", "alice"),
                    value: "s1".into(),
                },
                SavedGatewayRoute {
                    chat: ChatKey::new("mock", "chat-1", "chat-1"),
                    value: "s2".into(),
                },
            ],
            // `s2` looks like the better pick on both ranking axes.
            live_sids: vec!["s2".into()],
            ..saved
        })
        .unwrap(),
    )
    .unwrap();

    let mut restored = Gateway::new(fake, "alpha", alpha);
    restored.enable_persistence(tmp.path()).unwrap();
    assert_eq!(
        restored.current_session.values(),
        vec!["s1".to_string()],
        "a stopped sid is not a candidate, however it ranks"
    );
}

/// A poisoned focus-route lock must not swallow a write. Dropping one
/// makes `contains`/`get` answer "this chat has no session", which spawns a
/// phantom session or routes the next message to the wrong sid — the exact
/// bug class this table exists to prevent. The map is a `BTreeMap` mutated
/// one operation at a time, so it is still consistent after a panic:
/// recover through the poison rather than degrade.
#[tokio::test]
async fn a_poisoned_focus_lock_still_records_the_chats_session() {
    let routes = FocusRoutes::new(FocusScope::Thread);
    let chat = ChatKey::new("telegram", "339498819", "cryptorobsu");

    // Poison the lock the way a panic under it would.
    let poisoner = routes.clone();
    std::thread::spawn(move || {
        let _guard = poisoner.inner.write().unwrap();
        panic!("panic while holding the focus lock");
    })
    .join()
    .expect_err("the spawned thread panics");
    assert!(routes.inner.write().is_err(), "the lock is poisoned");

    routes.set(&chat, "s487");
    assert_eq!(
        routes.get(&chat),
        Some("s487".to_string()),
        "a poisoned lock must not lose the chat's focus"
    );
    assert!(routes.contains(&chat));
    assert!(routes.is_focused(&chat, "s487"));
    routes.remove(&chat);
    assert!(routes.get(&chat).is_none(), "…nor swallow its removal");
}

/// v0.8.23 review §3.2-5 (item 2a) — a WEB-owned session's answer gets NO
/// echo at all (the web console already shows its session context in its
/// own chrome). Own `FakeAdapter`/gateway, see the sibling roleless test
/// for why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_answer_context_echo_skips_web_channel() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let mut web_events = gateway.subscribe_events();
    gateway.submit_to_sid(&sid, "ping".into()).await.unwrap();
    let web_ev = recv_answer(&mut web_events).await;
    assert!(
        !web_ev.content.contains('→'),
        "web answers must not carry the IM-only context echo: {:?}",
        web_ev.content
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn internal_web_turn_mirrors_once_to_admin_telegram() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_global_telegram(&paths, vec!["chat-42".into(), "chat-99".into()]);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir);
    gateway.enable_project_creation(paths);
    let mut broadcast = gateway.subscribe_events();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    // No gateway submit at all: model a harness-internal background wakeup
    // with narration + final text inside one vendor turn. Unknown origin
    // must default to internal, and only the final boundary may mirror.
    let identity = format!("alpha-reviewer-{sid}");
    {
        let mut queued = fake.events.lock().await;
        queued.push_back((
            identity.clone(),
            agent_msg(
                |item| ThreadEvent::ItemCompleted { item },
                "background checkpoint",
            ),
        ));
        queued.push_back((
            identity.clone(),
            agent_msg(
                |item| ThreadEvent::ItemCompleted { item },
                "background final",
            ),
        ));
        queued.push_back((
            identity.clone(),
            ThreadEvent::TurnCompleted {
                turn_id: "background-turn".into(),
                usage: Default::default(),
                model: None,
                conclusion: None,
                continuation: patele_harness::TurnContinuation::Settled,
            },
        ));
    }
    fake.wake(&identity);

    let answers = recv_sink_answers(&mut events, 3).await;
    assert_eq!(answers.len(), 3, "two web answers + one final IM mirror");
    let web: Vec<_> = answers
        .iter()
        .filter(|event| event.channel == "web")
        .collect();
    assert_eq!(web.len(), 2, "web delivery remains byte-for-byte complete");
    assert_eq!(web[0].chat_id, "web-api");
    assert_eq!(web[0].content, "background checkpoint");
    assert_eq!(web[1].content, "background final");
    assert!(
        web.iter().all(|event| !event.interim),
        "no structured turn is open, so nothing says the turn goes on: {web:?}"
    );
    let mirror = answers
        .iter()
        .find(|event| event.channel == "telegram")
        .unwrap();
    assert_eq!(mirror.chat_id, "chat-42", "first allowlisted chat wins");
    assert_eq!(mirror.content, "[s1 alpha pi reviewer] background final");
    assert_eq!(mirror.sid.as_deref(), Some("s1"));
    assert!(
        events.try_recv().is_err(),
        "completed turn emits exactly one mirror"
    );
    let web_broadcast = [
        recv_answer(&mut broadcast).await,
        recv_answer(&mut broadcast).await,
    ];
    assert!(web_broadcast.iter().all(|event| event.channel == "web"));
    // #209 — the boundary publishes its ONE status-bearing Answer (the
    // interim lines above carry none): a content-less frame, never the
    // mirror's text.
    let boundary = recv_answer(&mut broadcast).await;
    assert!(
        boundary.content.is_empty() && boundary.status.is_some(),
        "{boundary:?}"
    );
    while let Ok(event) = broadcast.try_recv() {
        assert!(
            !matches!(event.kind, GatewayEventKind::Answer),
            "delivery-only mirror must not duplicate either web SSE ring: {event:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poisoned_admin_owner_uses_project_owner_for_delivery_and_rebuild() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_owned_project(&paths, "alpha", Some("user:ualice"));
    seed_global_telegram(&paths, vec!["admin-chat".into()]);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    // The write path now stamps the project principal, so poison the
    // PERSISTED metadata by hand — that is the state this test is about:
    // a `meta.json` written before ownership inherited the project (the
    // operator's on-disk fleet), which no migration will ever rewrite.
    let mut meta = read_session_meta(&project_dir, &sid).unwrap();
    assert_eq!(
        meta.owner, "user:ualice",
        "the spawn path stamps the tenant project's principal"
    );
    meta.owner = "user:web-api".to_string();
    write_session_meta(&project_dir, &meta).unwrap();

    let rebuild = gateway
        .plan_session_rebuild("alpha", project_dir, &meta, &web_api_chat())
        .unwrap();
    assert_eq!(
        rebuild.owner.identity(),
        "user:ualice",
        "restart repairs the effective owner from the project SoT"
    );

    gateway
        .submit_to_sid(&sid, "tenant-only result".into())
        .await
        .unwrap();
    let answers = recv_sink_answers(&mut events, 1).await;
    wait_for_turn_idle(&gateway, &sid).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(answers[0].channel, "web");
    assert_eq!(answers[0].chat_id, "ualice");
    assert!(
        events.try_recv().is_err(),
        "poisoned metadata must not mirror tenant output to admin Telegram"
    );
}

#[tokio::test]
async fn operator_project_keeps_delegated_session_caller_pool() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_owned_project(&paths, "alpha", Some("telegram:project-owner"));
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths);

    let sid = gateway
        .create_delegated_session(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            None,
            None,
        )
        .await
        .unwrap()
        .sid;
    let meta = read_session_meta(&project_dir, &sid).unwrap();
    assert_eq!(
        meta.owner, "user:web-api",
        "operator projects preserve the caller's session pool"
    );
}

/// THE REPORTED BUG (2026-07-30, real machine) — a tenant's IM `/status`
/// rendered NO `👥 直接子会话` block and under-counted "本项目其他 N 个会话"
/// while that tenant's WEB team page listed the very same children. The
/// children (`s22..s30`) had been spawned by an ambient `agent`, so
/// they carried the admin pool's owner (`user:web-api`); the LIVE gate read
/// that stored owner verbatim while its STOPPED twin (`chat_can_access_sid`)
/// already inherited the project principal — same chat, same project, same
/// session, visible when stopped and invisible when live. The web surface
/// gates at PROJECT level only, so the two frontends disagreed, which is
/// exactly what the §三 red line forbids ("ACL = 一个身份解析器 + 一套归属
/// 策略,两个前端共用"). project 是归属单元,session 继承 — including live.
#[tokio::test]
async fn tenant_status_lists_live_children_owned_by_the_admin_pool() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_owned_project(&paths, "alpha", Some("user:ualice"));
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", &project_dir);
    gateway.enable_project_creation(paths);

    // The tenant drives its own project from its per-tenant bot; `/new`
    // focuses the chat on s1, the parent of the delegation tree.
    let tenant = ChatKey::new("telegram@ualice", "111", "alice");
    gateway
        .handle_text("telegram@ualice", "111", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let child = gateway
        .create_delegated_session(
            "alpha".into(),
            "researcher".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: "s1".into(),
                depth: 0,
                role: "reviewer".into(),
            }),
            Some("delegated investigation".into()),
        )
        .await
        .unwrap()
        .sid;
    // Reproduce the operator's LIVE fleet: children whose owner is the
    // caller's admin pool, not the project's tenant. Reachable whenever a
    // session predates its project's ownership (spawned before the
    // inheritance rule, or spawned in a project a tenant claimed later) —
    // the ownership decision belongs to the project, so the gate must
    // resolve it at read time rather than trust the stamped owner.
    gateway.sessions.get_mut(&child).unwrap().owner = ChatKey::new("user", "web-api", "web-api");

    assert!(
        gateway.chat_can_access(&tenant, gateway.sessions.get(&child).unwrap()),
        "a LIVE session in a tenant-owned project belongs to that tenant"
    );
    let status = gateway.render_status(&tenant).await;
    assert!(
        status.contains(&format!("👥 直接子会话:\n      · {child} · pi")),
        "the tenant's /status must list its project's delegated children: {status}"
    );
}

/// The fallback leg must stay untouched: an operator-owned (or unowned)
/// project has NO tenant principal to inherit, so the stored owner still
/// decides and two admin IM chats on one bot stay isolated from each other
/// ("IM chat 之间互相隔离" — the 档0 rule the v0.8.13 same-project sharing
/// was reverted for; do not let project inheritance quietly re-add it).
#[tokio::test]
async fn the_owners_named_chats_share_sessions_a_guest_sees_none() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, _project_dir) = mirror_test_paths(&tmp);
    seed_owned_project(&paths, "ops", Some("user:web-api")); // operator pool
    seed_owned_project(&paths, "legacy", None); // legacy `patele init`
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "ops", paths.projects_root.join("ops"));
    // Both chats are NAMED in the allowlist ⇒ both are the operator.
    gateway.bind_operator_allowlist("telegram", ["111".to_string(), "222".to_string()]);
    gateway.enable_project_creation(paths);

    let rob = ChatKey::new("telegram", "111", "rob");
    let eve = ChatKey::new("telegram", "222", "eve");
    for slug in ["ops", "legacy"] {
        gateway.change_project(&rob, slug).unwrap();
        gateway.change_project(&eve, slug).unwrap();
        gateway
            .handle_text("telegram", "111", "rob", "/new pi reviewer")
            .await
            .unwrap();
        gateway
            .handle_text("telegram", "222", "eve", "/new pi reviewer")
            .await
            .unwrap();
        let focused = |chat: &ChatKey| {
            gateway
                .current_session
                .get(chat)
                .expect("/new focuses the chat")
        };
        let (mine, theirs) = (focused(&rob), focused(&eve));
        assert!(
            gateway.chat_can_access(&rob, gateway.sessions.get(&mine).unwrap()),
            "{slug}: a chat sees its own session"
        );
        // Owner 2026-10-05: the owner's NAMED IM chats share one pool.
        assert!(
            gateway.chat_can_access(&rob, gateway.sessions.get(&theirs).unwrap()),
            "{slug}: a named operator chat sees the owner's other chat's session"
        );
        assert!(
            gateway.chat_can_access(&eve, gateway.sessions.get(&mine).unwrap()),
            "{slug}: sharing is symmetric"
        );
        // A chat the allowlist does not name is a guest: it sees neither.
        let guest = ChatKey::new("telegram", "333", "mallory");
        for sid in [&mine, &theirs] {
            assert!(
                !gateway.chat_can_access(&guest, gateway.sessions.get(sid).unwrap()),
                "{slug}: a guest must not see the owner's {sid}"
            );
        }
    }
}

/// Live and stopped must answer identically for the SAME (chat, session):
/// the divergence IS the bug (a `/status` that hides what `/rename` reaches).
#[tokio::test]
async fn live_and_stopped_session_gates_agree() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_owned_project(&paths, "alpha", Some("user:ualice"));
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", &project_dir);
    gateway.enable_project_creation(paths);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    // Stamp the pre-inheritance owner on BOTH rungs of the ladder (live map
    // + on-disk meta), so the two gates read the same poisoned input.
    gateway.sessions.get_mut(&sid).unwrap().owner = ChatKey::new("user", "web-api", "web-api");
    let mut meta = read_session_meta(&project_dir, &sid).unwrap();
    meta.owner = "user:web-api".to_string();
    write_session_meta(&project_dir, &meta).unwrap();

    let tenant = ChatKey::new("telegram@ualice", "111", "alice");
    let live = gateway.chat_can_access(&tenant, gateway.sessions.get(&sid).unwrap());
    gateway.sessions.remove(&sid); // the session stops; meta.json stays
    let stopped = gateway.chat_can_access_sid(&tenant, &sid);
    assert_eq!(
        live, stopped,
        "one ownership policy: live and stopped cannot disagree"
    );
    assert!(live, "the tenant owns everything in its own project");
}

/// The WRITE path decides ownership once, in `plan_new_session`, so every
/// spawn entry (IM `/new`, REST `POST …/sessions`, MCP `agent`) is
/// covered without its own patch (§五 总纲 判据②). The persisted
/// `meta.owner` is what `patele-web` serves verbatim, so getting it right
/// here is what keeps the two frontends telling one story.
#[tokio::test]
async fn fresh_session_meta_owner_follows_project_ownership() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, _project_dir) = mirror_test_paths(&tmp);
    seed_owned_project(&paths, "tenant-proj", Some("user:ualice"));
    seed_owned_project(&paths, "ops", Some("user:web-api"));
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "ops", paths.projects_root.join("ops"));
    gateway.enable_project_creation(paths.clone());

    let tenant_sid = gateway
        .create_session_api_tuned(
            "tenant-proj".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
        )
        .await
        .unwrap()
        .sid;
    assert_eq!(
        read_session_meta(&paths.projects_root.join("tenant-proj"), &tenant_sid)
            .unwrap()
            .owner,
        "user:ualice",
        "a tenant project stamps its own principal on every fresh session"
    );

    let ops_sid = gateway
        .create_session_api(
            "ops".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    assert_eq!(
        read_session_meta(&paths.projects_root.join("ops"), &ops_sid)
            .unwrap()
            .owner,
        "user:web-api",
        "an operator project still stamps the caller-derived owner"
    );
}

/// `owner` is the resource identity; `reply_to` is the concrete delivery
/// frontend — inheriting the first must never rewrite the second. A tenant
/// bot creating a session in its own project keeps its TELEGRAM route;
/// pinning `reply_to` to `web:<tenant>` would silently kill IM delivery.
#[tokio::test]
async fn tenant_bot_spawn_keeps_its_im_reply_route() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_owned_project(&paths, "alpha", Some("user:ualice"));
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", &project_dir);
    gateway.enable_project_creation(paths);

    gateway
        .handle_text("telegram@ualice", "111", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let session = gateway.sessions.get("s1").expect("session s1");
    assert_eq!(session.owner.identity(), "user:ualice");
    let reply_to = session.reply_to.lock().unwrap().clone();
    assert_eq!(reply_to.channel, "telegram@ualice", "IM delivery survives");
    assert_eq!(reply_to.chat_id, "111");
    assert_eq!(
        read_session_meta(&project_dir, "s1").unwrap().owner,
        "user:ualice"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn internal_delegated_child_web_turn_does_not_mirror_to_admin_telegram() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_global_telegram(&paths, vec!["chat-42".into()]);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir);
    gateway.enable_project_creation(paths);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let parent = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let sid = gateway
        .create_delegated_session(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: parent,
                depth: 0,
                role: String::new(),
            }),
            None,
        )
        .await
        .unwrap()
        .sid;
    gateway
        .submit_to_sid(&sid, "delegated task done".into())
        .await
        .unwrap();
    fake.wake(&format!("alpha-reviewer-{sid}"));

    let answers = recv_sink_answers(&mut events, 1).await;
    wait_for_turn_idle(&gateway, &sid).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(answers[0].channel, "web");
    assert!(
        events.try_recv().is_err(),
        "a delegated child's final answer must reach only its parent notification path"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_web_turn_does_not_mirror_to_admin_telegram() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_global_telegram(&paths, vec!["chat-42".into()]);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake, "alpha", project_dir);
    gateway.enable_project_creation(paths);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    gateway
        .submit_web_sid(&sid, "human typed this".into(), "web-api")
        .await
        .unwrap();

    let answers = recv_sink_answers(&mut events, 1).await;
    wait_for_turn_idle(&gateway, &sid).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(answers[0].channel, "web");
    assert!(
        events.try_recv().is_err(),
        "a human web turn must not ping Telegram"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn internal_web_turn_without_global_telegram_is_silent() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake, "alpha", project_dir);
    gateway.enable_project_creation(paths);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    gateway
        .submit_to_sid(&sid, "background done".into())
        .await
        .unwrap();

    let answers = recv_sink_answers(&mut events, 1).await;
    wait_for_turn_idle(&gateway, &sid).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(answers[0].channel, "web");
    assert!(
        events.try_recv().is_err(),
        "missing creds are a silent skip"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn internal_tenant_web_turn_mirrors_to_its_linked_im() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    let mut tenants = patele_core::tenants::TenantRegistry::default();
    let alice = tenants.add("alice");
    tenants.link_chat(&alice.id, "telegram:alice-chat");
    tenants.set_telegram(
        &alice.id,
        Some(patele_core::tenants::TenantTelegram {
            bot_token: "456:alice".into(),
            allowed_chat_ids: Vec::new(),
            require_mention: false,
        }),
    );
    tenants.save(&paths.users_dir()).unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake, "alpha", project_dir);
    gateway.enable_project_creation(paths);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api_tuned(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            alice.id.clone(),
            SpawnTuning::default(),
        )
        .await
        .unwrap()
        .sid;
    gateway
        .submit_to_sid(&sid, "tenant background done".into())
        .await
        .unwrap();

    let answers = recv_sink_answers(&mut events, 2).await;
    wait_for_turn_idle(&gateway, &sid).await;
    let mirror = answers
        .iter()
        .find(|event| event.channel == format!("telegram@{}", alice.id))
        .expect("tenant mirror uses its own bot channel");
    assert_eq!(mirror.chat_id, "alice-chat");
    assert_eq!(
        mirror.content,
        "[s1 alpha pi reviewer] alpha-reviewer-s1 echo: tenant background done"
    );
    assert!(
        events.try_recv().is_err(),
        "tenant receives exactly one mirror"
    );
}

/// v0.9 T5 — completed turn appends one `kind:turn` row to the project's
/// experience.jsonl (derived index). Captures sid/turn_id/vendor + spawn
/// fingerprints; stream-json fake also carries usage/model so cost can
/// price when the model is known.
#[tokio::test]
async fn pump_appends_experience_turn_record() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    // Seed a role file so role_sha is non-None at spawn.
    let agents = project_dir.join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(agents.join("reviewer.md"), b"you are reviewer").unwrap();

    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let created = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap();
    let sid = created.sid.clone();
    // Fingerprints landed on meta at spawn.
    let meta = read_session_meta(&project_dir, &sid).unwrap();
    assert!(
        meta.role_sha.is_some(),
        "spawn must snapshot role_sha: {:?}",
        meta.role_sha
    );

    gateway
        .submit_to_sid(&sid, "do a thing".into())
        .await
        .unwrap();

    let exp_path = patele_harness::execution::experience::experience_jsonl_path(&project_dir);
    let mut found = None;
    for _ in 0..100 {
        if let Ok(recs) = patele_harness::execution::experience::read_all_experience(&project_dir) {
            if let Some(r) = recs.into_iter().find(|r| {
                matches!(
                    r,
                    patele_harness::execution::experience::ExperienceRecord::Turn(t)
                        if t.sid == sid
                )
            }) {
                found = Some(r);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let rec = found.unwrap_or_else(|| {
        panic!(
            "pump must append kind:turn experience to {}",
            exp_path.display()
        )
    });
    match rec {
        patele_harness::execution::experience::ExperienceRecord::Turn(t) => {
            assert_eq!(t.sid, sid);
            assert!(!t.turn_id.is_empty());
            assert_eq!(t.vendor, "pi");
            assert_eq!(t.role, "reviewer");
            assert_eq!(t.role_sha, meta.role_sha);
            // FakeAdapter emits usage and a model id; pi has no price
            // table, so cost comes only from a vendor-reported figure and
            // stays None here (the turn still carries its usage).
            assert!(t.usage.is_some(), "stream-json TurnCompleted carries usage");
            assert_eq!(t.model.as_deref(), Some("claude-sonnet-4-6"));
            assert_eq!(
                t.cost_usd, None,
                "pi is unpriced: no vendor-reported cost, so the turn carries none: usage={:?}",
                t.usage
            );
        }
        other => panic!("expected turn record, got {other:?}"),
    }
}

/// v0.8.11 E4 — a stream-json session has no chat-progress hooks, so the
/// pump must be its progress.jsonl writer: a completed turn lands a
/// `chat_turn_completed` event carrying the sid, so the session-list
/// activity classifier sees it as active. (Tmux sessions get this from
/// their Stop hook; the pump gates on protocol to avoid a double-write.)
#[tokio::test]
async fn stream_json_pump_mirrors_turn_to_progress_jsonl() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    // create_session_api defaults to the stream-json protocol.
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap();
    gateway
        .submit_to_sid(&sid, "do a thing".into())
        .await
        .unwrap();

    // The detached pump appends chat_turn_completed (carrying the sid) once
    // the FakeAdapter's TurnCompleted flows through. Poll the progress file.
    let progress = paths.progress_jsonl("alpha");
    let mut found = false;
    for _ in 0..100 {
        if let Ok(body) = std::fs::read_to_string(&progress) {
            if body.contains(patele_core::progress::CHAT_TURN_COMPLETED)
                && body.contains(&format!("\"{sid}\""))
            {
                found = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        found,
        "stream-json pump must mirror a chat_turn_completed carrying the sid to {}",
        progress.display()
    );
}

/// GitHub #197 A — the live regression, end to end through the pump.
/// A Pi turn that narrates before its receipt carries
/// `TurnCompleted.conclusion`; on the pre-fix arm that turn produced NO
/// `chat_turn_completed`, no experience row, no usage on its transcript
/// row and no meta fold — measured on excore, where s933's six completed
/// turns left the ledger empty. Accounting keys off the boundary, never
/// off what the turn said. The row count is asserted exactly: the answer
/// mirror and the boundary both run for this turn and must not double-bill.
#[tokio::test]
async fn narrated_turn_with_conclusion_reaches_ledger_experience_and_meta() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let receipt = "READY for review · checks GREEN · risk none";
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi)
            // start → narration → narration → receipt → boundary: the real
            // stream-json turn shape, so the answers ride the boundary as
            // one structured turn instead of being mirrored one by one.
            .with_turn_started()
            .with_turn_boundary()
            .with_assistant_messages(3)
            .with_turn_conclusion(receipt),
    );
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    gateway
        .submit_to_sid(&sid, "do a thing".into())
        .await
        .unwrap();

    let progress = paths.progress_jsonl("alpha");
    let ledger_rows = |()| {
        patele_core::progress::read_all_events(&progress)
            .unwrap_or_default()
            .into_iter()
            .filter(|event| {
                event.get("event").and_then(|value| value.as_str())
                    == Some(patele_core::progress::CHAT_TURN_COMPLETED)
                    && event.get("sid").and_then(|value| value.as_str()) == Some(sid.as_str())
            })
            .collect::<Vec<_>>()
    };
    let mut rows = Vec::new();
    for _ in 0..100 {
        rows = ledger_rows(());
        if !rows.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        rows.len(),
        1,
        "a narrated turn bills exactly once at its boundary; got {rows:?}"
    );
    let usage: patele_harness::UnifiedTokenUsage =
        serde_json::from_value(rows[0]["usage"].clone()).unwrap();
    assert_eq!(usage.total(), 1_500, "the boundary's usage rides the row");
    assert_eq!(rows[0]["model"].as_str(), Some("claude-sonnet-4-6"));

    let mut experience = None;
    let mut meta = None;
    for _ in 0..100 {
        experience = patele_harness::execution::experience::read_all_experience(&project_dir)
            .unwrap_or_default()
            .into_iter()
            .find_map(|record| match record {
                patele_harness::execution::experience::ExperienceRecord::Turn(turn)
                    if turn.sid == sid =>
                {
                    Some(turn)
                }
                _ => None,
            });
        meta = read_session_meta(&project_dir, &sid)
            .ok()
            .filter(|session| session.tokens_total == Some(1_500));
        if experience.is_some() && meta.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let experience = experience.expect("a narrated turn appends its experience row");
    assert_eq!(experience.usage.map(|value| value.total()), Some(1_500));
    assert_eq!(
        experience.cost_usd, None,
        "pi is unpriced in this fork, so the turn carries no cost: {:?}",
        experience.cost_usd
    );
    let meta = meta.expect("a narrated turn folds into meta tokens/cost");
    assert_eq!(meta.tokens_total, Some(1_500));
    assert_eq!(
        meta.cost_usd, None,
        "meta.cost_usd stays blank because pi is unpriced: {:?}",
        meta.cost_usd
    );
    assert_eq!(meta.observed_model.as_deref(), Some("claude-sonnet-4-6"));

    // The usage on the FINAL transcript row comes from the same accounting
    // projection, so it went null on the pre-fix arm too.
    let turns =
        patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &sid).unwrap();
    let last = turns
        .iter()
        .rev()
        .find(|turn| !turn.assistant.is_empty())
        .expect("the pump mirrors the answer");
    assert_eq!(
        last.conclusion.as_deref(),
        Some(receipt),
        "the final row carries the turn's conclusion (issue #196)"
    );
    assert!(
        !last.usage.is_null(),
        "the final answer row carries the turn's usage: {:?}",
        last.usage
    );
}

/// GitHub #197 A — a successful turn that produced no answer text (a pure
/// tool run) still burned tokens, so it still bills. Accounting hangs off
/// the boundary, not off the presence of an answer to mirror.
#[tokio::test]
async fn silent_success_turn_is_still_accounted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi)
            .with_turn_boundary()
            .with_empty_answer(),
    );
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    gateway
        .submit_to_sid(&sid, "do a thing".into())
        .await
        .unwrap();

    let progress = paths.progress_jsonl("alpha");
    let mut row = None;
    for _ in 0..100 {
        row = patele_core::progress::read_all_events(&progress)
            .unwrap_or_default()
            .into_iter()
            .find(|event| {
                event.get("event").and_then(|value| value.as_str())
                    == Some(patele_core::progress::CHAT_TURN_COMPLETED)
                    && event.get("sid").and_then(|value| value.as_str()) == Some(sid.as_str())
            });
        if row.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let row = row.unwrap_or_else(|| {
        panic!(
            "an answerless successful turn still bills to {}",
            progress.display()
        )
    });
    let usage: patele_harness::UnifiedTokenUsage =
        serde_json::from_value(row["usage"].clone()).unwrap();
    assert_eq!(usage.total(), 1_500);
}

#[tokio::test]
async fn failed_turn_usage_reaches_ledger_experience_and_meta() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_failure("output truncated"));
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    gateway
        .submit_to_sid(&sid, "do a thing".into())
        .await
        .unwrap();

    let progress = paths.progress_jsonl("alpha");
    let mut ledger_row = None;
    for _ in 0..100 {
        ledger_row = patele_core::progress::read_all_events(&progress)
            .unwrap_or_default()
            .into_iter()
            .find(|event| {
                event.get("event").and_then(|value| value.as_str())
                    == Some(patele_core::progress::CHAT_TURN_COMPLETED)
                    && event.get("sid").and_then(|value| value.as_str()) == Some(sid.as_str())
            });
        if ledger_row.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let ledger_row = ledger_row.unwrap_or_else(|| {
        panic!(
            "failed turn must append one usage ledger row to {}",
            progress.display()
        )
    });
    let usage: patele_harness::UnifiedTokenUsage =
        serde_json::from_value(ledger_row["usage"].clone()).unwrap();
    assert_eq!(usage.total(), 1_500);
    assert_eq!(usage.reported_cost_usd, Some(0.42));
    assert_eq!(ledger_row["model"].as_str(), Some("vendor-reported-model"));

    let mut experience = None;
    let mut meta = None;
    for _ in 0..100 {
        experience = patele_harness::execution::experience::read_all_experience(&project_dir)
            .unwrap_or_default()
            .into_iter()
            .find_map(|record| match record {
                patele_harness::execution::experience::ExperienceRecord::Turn(turn)
                    if turn.sid == sid =>
                {
                    Some(turn)
                }
                _ => None,
            });
        meta = read_session_meta(&project_dir, &sid)
            .ok()
            .filter(|session| {
                session.tokens_total == Some(1_500) && session.cost_usd == Some(0.42)
            });
        if experience.is_some() && meta.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let experience = experience.expect("failed terminal event must append experience row");
    assert_eq!(experience.usage.map(|value| value.total()), Some(1_500));
    assert_eq!(experience.cost_usd, Some(0.42));
    let meta = meta.expect("failed terminal event must refresh token/cost meta");
    assert_eq!(meta.tokens_total, Some(1_500));
    assert_eq!(meta.cost_usd, Some(0.42));
    assert_eq!(
        meta.observed_model.as_deref(),
        Some("vendor-reported-model"),
        "the vendor-stamped turn model must survive into meta.json — it is what \
         the team view shows for this session after it leaves the live map"
    );
}

/// Resuming a released session can be slow (e.g. stream-json waits for
/// `system:init`). The web API shares the same Gateway mutex, so the resume
/// must not hold that lock while awaiting the adapter; otherwise every
/// other request blocks behind one cold start. The `_shared` path builds
/// the rebuild plan under the lock, then spawns OUTSIDE it.
///
/// (This used to exercise the BOOT restore, which cold-started every
/// previously-live sid. Boot spawns nothing now — see
/// `reconcile_restored_sessions` — so the same lock discipline is asserted
/// where the cold start actually happens: the on-demand resume.)
#[tokio::test]
async fn released_session_resume_does_not_hold_gateway_lock_while_adapter_waits() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();

    // Seed: create s1 so its meta.json + routing.json (live_sids=[s1]) persist.
    let seed = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(seed, "alpha", project_dir.clone());
    gateway.enable_persistence(tmp.path()).unwrap();
    let sid = gateway
        .create_session_api_proto(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
        )
        .await
        .unwrap();
    assert_eq!(sid, "s1");
    drop(gateway);

    // Restart with a SLOW cold start (Wave-2 rebuilds via start_thread).
    let slow = Arc::new(
        FakeAdapter::new(AgentVendor::Pi).with_start_delay(std::time::Duration::from_millis(250)),
    );
    let mut restored = Gateway::new(slow.clone(), "alpha", project_dir);
    restored.enable_persistence(tmp.path()).unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(restored));

    // The boot pass itself is now pure bookkeeping: no spawn, no lock held
    // across an adapter await.
    Gateway::reconcile_restored_sessions_shared(Arc::clone(&gateway)).await;
    assert_eq!(
        slow.starts.load(Ordering::SeqCst),
        0,
        "boot must not cold-start anything"
    );

    let resume_task = tokio::spawn({
        let gateway = Arc::clone(&gateway);
        async move {
            Gateway::resume_stopped_session_shared(
                gateway,
                "s1",
                "user:web-api",
                None,
                GatewayDeadline::start(),
            )
            .await
            .unwrap()
        }
    });
    // Wait until the cold-start spawn is in flight.
    for _ in 0..50 {
        if slow.starts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(slow.starts.load(Ordering::SeqCst), 1);

    // The lock must stay obtainable while the 250ms spawn is in flight (the
    // spawn runs OUTSIDE the lock). The session is inserted only AFTER the
    // spawn completes, so it is not yet in the live map here.
    {
        let guard = tokio::time::timeout(std::time::Duration::from_millis(50), gateway.lock())
            .await
            .expect("gateway lock must stay available while a resume awaits the adapter");
        assert!(
            guard.session_views().is_empty(),
            "rebuilt session is applied only after the spawn completes"
        );
    }

    assert_eq!(resume_task.await.unwrap(), "s1");
    // After the resume completes, the session is resident again.
    assert_eq!(gateway.lock().await.session_views().len(), 1);
}

/// A paneless session must open its file-backed BUSY window at SUBMIT, not
/// at completion. `progress.jsonl` is what every out-of-process reader
/// classifies activity from (MCP `agent_read`/`agent_read`, web,
/// CLI), and mirroring only the turn's end left the newest row on the
/// PREVIOUS turn's `chat_turn_completed` — an idle boundary — for the whole
/// of the next turn. A parent that polled its child right after dispatching
/// work read `idle` and collected the previous answer as the new one.
#[tokio::test]
async fn paneless_submit_opens_the_busy_window_before_the_turn_completes() {
    use patele_core::stall::classify_progress_activity_for_sid;
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    // create_session_api defaults to the stream-json protocol.
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap();
    let progress = paths.progress_jsonl("alpha");

    // Turn 1 runs to completion, leaving an idle tail — the exact state the
    // false-`idle` verdict came from.
    gateway.submit_to_sid(&sid, "first".into()).await.unwrap();
    let mut settled = false;
    for _ in 0..100 {
        let events = patele_core::progress::read_all_events(&progress).unwrap_or_default();
        // Wait for the pump's own completion row, not merely for an `idle`
        // verdict — an empty file also classifies as idle, which would let
        // the real assertion below pass without the tail it is about.
        let completed = events.iter().any(|e| {
            patele_core::progress::event_sid(e) == Some(sid.as_str())
                && e.get("event").and_then(|v| v.as_str())
                    == Some(patele_core::progress::CHAT_TURN_COMPLETED)
        });
        if completed
            && classify_progress_activity_for_sid(&events, &sid, 0, chrono::Utc::now())
                .status
                .activity
                == "idle"
        {
            settled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        settled,
        "turn 1 must settle to idle before turn 2 is judged"
    );

    // Turn 2: the submit itself must flip the file-backed verdict to
    // `working`. Read synchronously right after submit — no pump event has
    // to land first, which is the point.
    gateway.submit_to_sid(&sid, "second".into()).await.unwrap();
    let events = patele_core::progress::read_all_events(&progress).unwrap();
    assert_eq!(
        classify_progress_activity_for_sid(&events, &sid, 0, chrono::Utc::now())
            .status
            .activity,
        "working",
        "submitting a turn must open the busy window: {events:#?}"
    );
    let opened = events
        .iter()
        .rev()
        .find(|e| patele_core::progress::event_sid(e) == Some(sid.as_str()))
        .expect("a sid-tagged row");
    assert_eq!(
        opened["event"],
        patele_core::progress::CHAT_TURN_USER_PROMPT
    );
    assert_eq!(
        opened["prompt_excerpt"], "second",
        "the row carries the turn's own prompt, not the previous one's"
    );
}

/// The mid-turn heartbeat: a turn that keeps producing events keeps
/// refreshing its own `progress.jsonl` tail, so a long turn never ages into
/// `stale` while it is demonstrably working. Cadence is injected so the
/// assertion does not wait out the production minute.
#[tokio::test]
async fn paneless_pump_heartbeats_a_long_turn() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    // TurnStarted opens the window; no turn boundary, so the turn stays in
    // flight and its item events are what the heartbeat rides on.
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_started());
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths.clone());
    gateway.set_turn_heartbeat_interval(std::time::Duration::ZERO);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap();
    gateway
        .submit_to_sid(&sid, "long job".into())
        .await
        .unwrap();

    let progress = paths.progress_jsonl("alpha");
    let mut beat = None;
    for _ in 0..100 {
        let events = patele_core::progress::read_all_events(&progress).unwrap_or_default();
        beat = events.into_iter().find(|e| {
            e.get("event").and_then(|v| v.as_str())
                == Some(patele_core::progress::CHAT_TURN_RUNNING_LONG)
        });
        if beat.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let beat = beat.expect("an in-flight paneless turn must emit a heartbeat row");
    // Tagged with the sid — the classifier selects a session's newest row by
    // sid, so an untagged heartbeat would be invisible to the session it
    // describes and would leak onto its siblings via the project-tail
    // fallback.
    assert_eq!(patele_core::progress::event_sid(&beat), Some(sid.as_str()));
    assert_eq!(beat["slug"], "alpha");
    assert!(!patele_core::progress::is_idle(Some(&beat)));
}

/// Wait until the pump has observed `count` events for `sid` — the
/// liveness counter it bumps before any branch, so this is "the pump has
/// SEEN the scripted events", not "it delivered them". Lets a delivery
/// assertion be about the delivery decision instead of about timing.
async fn wait_for_observed_events(gateway: &Gateway, sid: &str, count: u64) {
    for _ in 0..200 {
        if gateway.sessions[sid].activity_events.load(Ordering::SeqCst) >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the pump never observed {count} events on {sid}");
}

/// Drain whatever the broadcast tee holds right now and report whether an
/// `Answer` was among it. A lag is not evidence of no answer — the frames
/// it skipped are unknown — so it fails loudly rather than reading as a
/// quiet channel.
fn answered_yet(events: &mut tokio::sync::broadcast::Receiver<GatewayEvent>) -> bool {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut answered = false;
    loop {
        match events.try_recv() {
            Ok(event) => answered |= matches!(event.kind, GatewayEventKind::Answer),
            Err(TryRecvError::Empty | TryRecvError::Closed) => return answered,
            Err(TryRecvError::Lagged(n)) => panic!("the tee dropped {n} frames unread"),
        }
    }
}

/// GitHub #206 — THE REPORTED BUG (excore/s1072, 2026-09-11): a session
/// whose turn could not end (a `/goal` Stop hook refused to stop it for
/// 11.7 hours) answered a question in 57 seconds, and the chat got
/// NOTHING: the pump holds a turn-bounded protocol's assistant messages
/// until the turn's boundary, so a turn that never ends never delivers.
///
/// A message the vendor absorbed INTO the running turn is what makes the
/// difference between narration and a reply someone is waiting for, so
/// text produced after it goes out at once — no boundary required.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_absorbed_mid_turn_is_answered_before_the_boundary() {
    // No `with_turn_boundary`: this turn NEVER ends, exactly as reported.
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_started());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let mut events = gateway.subscribe_events();
    gateway
        .handle_text("mock", "chat-1", "alice", "long job")
        .await
        .unwrap();
    // TurnStarted + one assistant message: narration inside a turn nobody
    // is waiting on stays held (it is batched so the boundary can stamp
    // the turn's final row).
    wait_for_observed_events(&gateway, "s1", 2).await;
    assert!(
        !answered_yet(&mut events),
        "narration with nobody waiting is still batched for the boundary"
    );

    // The human asks something while the turn runs. The adapter absorbs it
    // into that turn (Injected), so the turn is now answering a question.
    gateway
        .handle_text("mock", "chat-1", "alice", "汇报进度")
        .await
        .unwrap();
    let first = recv_answer(&mut events).await;
    let second = recv_answer(&mut events).await;
    assert!(
        first.content.contains("echo: long job"),
        "the held narration goes out with the release: {first:?}"
    );
    assert!(
        second.content.contains("echo: 汇报进度"),
        "and so does the answer to the absorbed question: {second:?}"
    );
    assert!(
        first.status.is_none() && second.status.is_none(),
        "no boundary happened, so no row claims the turn's status"
    );
    assert!(
        gateway.session_turn_in_flight("s1"),
        "sanity: the turn is still running — delivery did not wait for it"
    );
    let turns = patele_harness::execution::turns_mirror::read_all_turns(proj.path(), "s1").unwrap();
    let said: Vec<&str> = turns
        .iter()
        .filter(|turn| !turn.assistant.is_empty())
        .map(|turn| turn.assistant.as_str())
        .collect();
    assert_eq!(
        said.len(),
        2,
        "both rows are durable when delivered: {said:?}"
    );
}

/// GitHub #206 (P1) — nobody has to ask: a turn that keeps its text longer
/// than one liveness heartbeat has stopped batching and started hiding, so
/// the hold expires and the text goes to the chat on its own. Cadence is
/// injected (0 = expire immediately) so the assertion does not wait out
/// the production minute.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_narration_goes_out_once_the_hold_outlives_a_heartbeat() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_started());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway.set_turn_heartbeat_interval(std::time::Duration::ZERO);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let mut events = gateway.subscribe_events();
    gateway
        .handle_text("mock", "chat-1", "alice", "long job")
        .await
        .unwrap();

    let answer = recv_answer(&mut events).await;
    assert!(
        answer.content.contains("echo: long job"),
        "an expired hold delivers without a boundary: {answer:?}"
    );
    assert!(answer.status.is_none(), "a mid-turn row carries no status");
}

/// #209 — a new pump numbers rows after the highest one on disk. Counting
/// text rows re-issued a closing row's id after every resume, and a turn id
/// already in `notified_turns` silently swallowed the completion reusing it.
#[test]
fn a_new_pump_numbers_past_every_row_it_wrote() {
    let row = |id: &str, text: &str| patele_harness::execution::turns_mirror::TurnRecord {
        exec_turn_id: None,
        continues_exec_turn: None,
        turn_id: id.into(),
        ts: chrono::Utc::now(),
        vendor: "claude".into(),
        role: String::new(),
        user: String::new(),
        assistant: text.into(),
        usage: serde_json::Value::Null,
        status: None,
        tool_calls: Vec::new(),
        attachments: Vec::new(),
        outcome: None,
        error_kind: None,
        error: None,
        conclusion: None,
    };
    let rows = vec![
        row("s7-1", "released mid-turn"),
        row("s7-2", "released mid-turn"),
        row("s7-3", ""),
        row("input-18d8", ""),
        row("s7-recovered-1790000000000", "recovered"),
        row("interrupted:sj-1", "cut"),
        row("s70-9", "another session's prefix"),
    ];
    let project = tempfile::TempDir::new().unwrap();
    let digest = |sid: &str| {
        patele_harness::execution::turns_mirror::digest(project.path(), sid)
            .unwrap()
            .max_answer_seq
    };
    assert_eq!(digest("s7"), 0);
    for row in &rows {
        patele_harness::execution::turns_mirror::append_turn(project.path(), "s7", row).unwrap();
    }
    assert_eq!(digest("s7"), 3);
}

/// #209 — the parent hears the WHOLE turn: a long turn reaches the ledger
/// in pieces, and telling the parent only the last piece dropped the reply
/// its child gave to a mid-turn steer (issue #192).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_written_in_pieces_reports_every_piece_to_its_parent() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway.set_turn_heartbeat_interval(std::time::Duration::ZERO);
    let (dtx, mut drx) = tokio::sync::mpsc::unbounded_channel();
    gateway.set_delegation_notifier_tx(dtx);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let identity = "alpha-reviewer-s1".to_string();
    {
        let mut queued = fake.events.lock().await;
        for event in [
            ThreadEvent::TurnStarted {
                turn_id: "t-pieces".into(),
                opening: patele_harness::TurnOpening::Submitted,
            },
            agent_msg(
                |item| ThreadEvent::ItemCompleted { item },
                "replied to the steer",
            ),
            agent_msg(|item| ThreadEvent::ItemCompleted { item }, "all green"),
            ThreadEvent::TurnCompleted {
                turn_id: "t-pieces".into(),
                usage: Default::default(),
                model: None,
                conclusion: None,
                continuation: patele_harness::TurnContinuation::Settled,
            },
        ] {
            queued.push_back((identity.clone(), event));
        }
    }
    fake.wake(&identity);

    let signal = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(crate::delegation::DelegationPulse::Signal(signal)) = drx.recv().await {
                if signal.boundary {
                    return signal;
                }
            }
        }
    })
    .await
    .expect("the boundary signals the parent");
    assert_eq!(signal.tail, "replied to the steer\n\nall green");
    assert_eq!(signal.conclusion.as_deref(), Some("all green"));
    // Only the boundary tells the watchdog the turn answered: its two
    // interim lines never did, and the answer-less boundary still does.
    let visible = gateway.sessions["s1"].visible_events.load(Ordering::SeqCst);
    assert_eq!(
        visible, 1,
        "the boundary, and only the boundary, disarms the watchdog"
    );
}

/// #209 — the hold is bounded by a CLOCK, not by the vendor's next event.
/// A session that says "running the suite now" and then sits in a silent
/// twenty-minute tool produces no event at all; waiting for one to notice
/// the expired hold kept the line unsent until the tool returned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_vendor_cannot_hold_what_its_session_said() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_started());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    let heartbeat = std::time::Duration::from_millis(150);
    gateway.set_turn_heartbeat_interval(heartbeat);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let mut events = gateway.subscribe_events();
    let asked = Instant::now();
    gateway
        .handle_text("mock", "chat-1", "alice", "long job")
        .await
        .unwrap();

    // The fake says one line and then nothing, and never ends the turn.
    let answer = recv_answer(&mut events).await;
    assert!(answer.content.contains("echo: long job"), "{answer:?}");
    assert!(
        answer.status.is_none(),
        "the turn is still running: {answer:?}"
    );
    assert!(answer.interim, "and it says so: {answer:?}");
    assert!(
        asked.elapsed() >= heartbeat,
        "it was held for one heartbeat first, to fold what follows"
    );
    assert!(gateway.session_turn_in_flight("s1"));
}

/// #209 — a message a structured turn says on its way closes the progress
/// card above it WITHOUT calling the turn done: web readers counted a
/// `✅ done` card as the end of the turn and dropped Stop mid-turn. Only the
/// boundary writes `✅ done`, and an answer-less boundary still closes its
/// card.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interim_message_seals_its_card_and_only_the_boundary_is_done() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway.set_turn_heartbeat_interval(std::time::Duration::ZERO);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let mut events = gateway.subscribe_events();
    let identity = "alpha-reviewer-s1".to_string();
    let tool = |id: &str, done: bool| {
        let item = ThreadItem {
            id: id.into(),
            details: ThreadItemDetails::ToolCall {
                name: "Bash".into(),
                args: serde_json::json!({"command": "make test"}),
                output: None,
            },
        };
        if done {
            ThreadEvent::ItemCompleted { item }
        } else {
            ThreadEvent::ItemStarted { item }
        }
    };
    {
        let mut queued = fake.events.lock().await;
        for event in [
            ThreadEvent::TurnStarted {
                turn_id: "t-cards".into(),
                opening: patele_harness::TurnOpening::Submitted,
            },
            tool("tool-1", false),
            tool("tool-1", true),
            agent_msg(
                |item| ThreadEvent::ItemCompleted { item },
                "tests are running",
            ),
            tool("tool-2", false),
            tool("tool-2", true),
            ThreadEvent::TurnCompleted {
                turn_id: "t-cards".into(),
                usage: Default::default(),
                model: None,
                conclusion: None,
                continuation: patele_harness::TurnContinuation::Settled,
            },
        ] {
            queued.push_back((identity.clone(), event));
        }
    }
    fake.wake(&identity);

    let mut finals: Vec<(String, bool)> = Vec::new();
    let mut boundary_seen = false;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !boundary_seen {
            let ev = events.recv().await.expect("broadcast open");
            match &ev.kind {
                GatewayEventKind::Progress { done: true, .. } => {
                    finals.push((ev.content.clone(), false));
                }
                GatewayEventKind::Answer if ev.status.is_some() => boundary_seen = true,
                GatewayEventKind::Answer => finals.push((ev.content.clone(), true)),
                _ => {}
            }
        }
    })
    .await
    .expect("the turn reaches its boundary");
    assert_eq!(
        finals,
        vec![
            ("↳ 1 tools · 0 files".to_string(), false),
            ("tests are running".to_string(), true),
            ("✅ done · 1 tools · 0 files".to_string(), false),
        ],
        "sealed card, the message, then the boundary's done card"
    );
}

/// #209 — what a turn said before it failed was produced and paid for; the
/// failure used to `clear()` it with the hold. It goes out as ordinary
/// narration AHEAD of the failure row, and only the failure row is marked
/// failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_turn_still_delivers_what_it_said_first() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let mut events = gateway.subscribe_events();
    let identity = "alpha-reviewer-s1".to_string();
    {
        let mut queued = fake.events.lock().await;
        queued.push_back((
            identity.clone(),
            ThreadEvent::TurnStarted {
                turn_id: "t-fail".into(),
                opening: patele_harness::TurnOpening::Submitted,
            },
        ));
        queued.push_back((
            identity.clone(),
            agent_msg(
                |item| ThreadEvent::ItemCompleted { item },
                "checking the logs",
            ),
        ));
        queued.push_back((
            identity.clone(),
            ThreadEvent::TurnFailed {
                turn_id: "t-fail".into(),
                err: patele_harness::ThreadErrorEvent {
                    kind: "vendor_error".into(),
                    message: "the provider fell over".into(),
                },
                usage: Default::default(),
                model: None,
            },
        ));
    }
    fake.wake(&identity);

    let said = recv_answer(&mut events).await;
    assert_eq!(said.content, "checking the logs", "{said:?}");
    assert!(said.status.is_none() && said.interim, "{said:?}");
    let failed = recv_answer(&mut events).await;
    assert!(
        failed.content.contains("the provider fell over"),
        "{failed:?}"
    );
    assert!(!failed.interim, "{failed:?}");
    assert!(
        failed.status.is_some(),
        "the failure is the boundary: {failed:?}"
    );

    let rows = patele_harness::execution::turns_mirror::read_all_turns(proj.path(), "s1").unwrap();
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| !row.assistant.is_empty())
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].assistant, "checking the logs");
    assert_eq!(
        rows[0].outcome, None,
        "narration is not the failure: {rows:?}"
    );
    assert_eq!(rows[1].outcome.as_deref(), Some("failed"), "{rows:?}");
}

/// GitHub #206 — text released mid-turn leaves the boundary with nothing
/// to attach the turn's status line to, so the boundary owes the chat its
/// CLOSING receipt: a chat that read live narration for hours must still
/// learn the turn ended, with the model / ctx / turn / cost it ended on.
/// The receipt is the status line ALONE — never a second copy of text the
/// chat already has. #209 — and the line is phone text, delivered to the
/// IM chat only; the web stream gets the same boundary as a content-less
/// status frame, not a bubble holding nothing but a status line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_released_mid_flight_closes_with_its_status_line() {
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi)
            .with_turn_started()
            .with_turn_boundary()
            .with_turn_boundary_status(ThreadStatus {
                model: Some("claude-sonnet-4-6".into()),
                context: Some(patele_harness::ContextUsage::known(
                    19,
                    100,
                    patele_harness::ContextSource::Reported,
                )),
                ..Default::default()
            }),
    );
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway.set_turn_heartbeat_interval(std::time::Duration::ZERO);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    while rx.try_recv().is_ok() {}
    let mut events = gateway.subscribe_events();
    gateway
        .handle_text("mock", "chat-1", "alice", "long job")
        .await
        .unwrap();

    // The IM chat: the released text, then the status line alone.
    let delivered = recv_sink_answers(&mut rx, 2).await;
    assert!(delivered[0].content.contains("echo: long job"));
    assert!(delivered[0].status.is_none(), "{delivered:?}");
    let receipt = &delivered[1];
    assert!(
        receipt
            .content
            .starts_with("→ alpha/s1 (reviewer) · pi · claude-sonnet-4-6"),
        "the boundary pays back the status line: {receipt:?}"
    );
    assert!(
        !receipt.content.contains("echo: long job"),
        "and never re-sends text the chat already has: {receipt:?}"
    );
    assert_eq!(
        receipt.status.as_ref().map(|status| status.turn),
        Some(1),
        "the receipt carries the ended turn's own status"
    );

    // The web stream: the same text, then a content-less boundary frame.
    let answer = recv_answer(&mut events).await;
    assert!(answer.content.contains("echo: long job"));
    let closing = recv_answer(&mut events).await;
    assert!(
        closing.content.is_empty(),
        "no status-line bubble on the web: {closing:?}"
    );
    assert_eq!(closing.status.as_ref().map(|status| status.turn), Some(1));
    assert!(
        answer.interim && !closing.interim,
        "{answer:?} / {closing:?}"
    );

    // …and the ledger says the turn ended: a status-bearing closing row.
    let rows = patele_harness::execution::turns_mirror::read_all_turns(proj.path(), "s1").unwrap();
    let closing_row = rows.last().expect("rows");
    assert!(closing_row.assistant.is_empty(), "{rows:?}");
    assert_eq!(
        closing_row.status.as_ref().map(|status| status.turn),
        Some(1),
        "{rows:?}"
    );
}

/// A turn that DIES must close its busy window on disk, not just in memory.
/// The pump clears its in-process markers on a canonical failure; now that
/// submit opens a DURABLE busy window, the file-backed boundary has to land
/// too, or a dead session reads `working` and then `stale` forever to every
/// parent polling it. (`TurnFailed` closes it through the shared terminal
/// accounting row, which deliberately carries a failed turn's usage.)
#[tokio::test]
async fn paneless_turn_failure_closes_the_busy_window() {
    use patele_core::stall::classify_progress_activity_for_sid;
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_failure("boom"));
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap();
    gateway.submit_to_sid(&sid, "doomed".into()).await.unwrap();

    let progress = paths.progress_jsonl("alpha");
    let mut settled = false;
    for _ in 0..100 {
        let events = patele_core::progress::read_all_events(&progress).unwrap_or_default();
        if classify_progress_activity_for_sid(&events, &sid, 0, chrono::Utc::now())
            .status
            .activity
            == "idle"
        {
            settled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let events = patele_core::progress::read_all_events(&progress).unwrap_or_default();
    assert!(settled, "a failed turn must settle to idle: {events:#?}");
    let closed = events
        .iter()
        .rev()
        .find(|e| patele_core::progress::event_sid(e) == Some(sid.as_str()))
        .expect("a sid-tagged row");
    assert_eq!(
        closed["event"],
        patele_core::progress::CHAT_TURN_COMPLETED,
        "the shared terminal-accounting row is what closes the window"
    );
    // Exactly one closing row — the busy window must not be closed twice.
    assert_eq!(
        events
            .iter()
            .filter(|e| {
                patele_core::progress::event_sid(e) == Some(sid.as_str())
                    && e.get("event").and_then(|v| v.as_str())
                        == Some(patele_core::progress::CHAT_TURN_COMPLETED)
            })
            .count(),
        1,
        "one terminal row per turn: {events:#?}"
    );
}

/// A terminal session already writes `chat_turn_user_prompt` from its own
/// `UserPromptSubmit` hook. The gateway must not write a second one.
#[tokio::test]
async fn terminal_submit_does_not_double_write_the_turn_open_row() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi).with_turn_boundary());
    let mut gateway = Gateway::new(fake, "alpha", project_dir.clone());
    gateway.enable_project_creation(paths.clone());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);

    let sid = gateway
        .create_session_api_proto(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::Terminal,
            "web-api".into(),
        )
        .await
        .unwrap()
        .sid;
    gateway.submit_to_sid(&sid, "hello".into()).await.unwrap();

    let events =
        patele_core::progress::read_all_events(&paths.progress_jsonl("alpha")).unwrap_or_default();
    assert!(
        !events.iter().any(|e| {
            e.get("event").and_then(|v| v.as_str())
                == Some(patele_core::progress::CHAT_TURN_USER_PROMPT)
        }),
        "the hook owns this row for terminal sessions: {events:#?}"
    );
}

/// v0.8.x (concurrency review §4.1 P1) — head-of-line regression: chat A's
/// message triggers the IMPLICIT first-message spawn (slow, via a
/// delayed `FakeAdapter::start_thread`); chat B's message to an
/// ALREADY-LIVE session must complete without waiting for A's spawn.
/// Drives `handle_message_shared` directly — the same entry point the
/// daemon's `spawn_inbound_consumer` uses for this exact shape — with A
/// on its own task (mirroring the daemon backgrounding it) and B run
/// inline (mirroring the daemon's loop moving straight on to the next
/// chat). Timing assertion is loose (well under the 250ms spawn delay)
/// to avoid flake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handle_message_shared_does_not_block_other_chats_behind_a_slow_spawn() {
    let tmp = tempfile::TempDir::new().unwrap();
    let slow = Arc::new(
        FakeAdapter::new(AgentVendor::Pi).with_start_delay(std::time::Duration::from_millis(250)),
    );
    let mut gw = Gateway::new(slow.clone(), "alpha", tmp.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(tx);
    // Chat B already has a live session BEFORE the concurrent phase below
    // (its own spawn also pays the adapter's delay, but that is setup,
    // not what this test measures).
    gw.handle_text("telegram", "chat-b", "bob", "hello")
        .await
        .unwrap();
    assert_eq!(slow.starts.load(Ordering::SeqCst), 1);
    let gateway = Arc::new(tokio::sync::Mutex::new(gw));

    // Chat A: a brand-new chat's first message — implicit spawn, slow.
    let gw_a = Arc::clone(&gateway);
    let a_task = tokio::spawn(async move {
        let start = std::time::Instant::now();
        let result = Gateway::handle_message_shared(
            gw_a,
            "telegram",
            "chat-a",
            "alice",
            None,
            "a-1",
            "hi there",
            &[],
            None,
        )
        .await;
        (result, start.elapsed())
    });

    // Wait until chat A's spawn is actually in flight (entered
    // `start_thread`'s delay) before driving chat B, so this exercises
    // "B runs WHILE A's spawn is in flight" rather than an arbitrary race.
    for _ in 0..100 {
        if slow.starts.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        slow.starts.load(Ordering::SeqCst),
        2,
        "chat A's spawn must have started"
    );

    // Chat B: existing session, plain text — must complete promptly, NOT
    // queue behind chat A's 250ms spawn.
    let b_start = std::time::Instant::now();
    let b_result = Gateway::handle_message_shared(
        Arc::clone(&gateway),
        "telegram",
        "chat-b",
        "bob",
        None,
        "b-1",
        "still there?",
        &[],
        None,
    )
    .await;
    let b_elapsed = b_start.elapsed();
    assert!(
        b_result.is_ok(),
        "chat B's message must succeed: {b_result:?}"
    );
    assert!(
        b_elapsed < std::time::Duration::from_millis(150),
        "chat B must not queue behind chat A's slow spawn (took {b_elapsed:?})"
    );

    let (a_result, a_elapsed) = a_task.await.unwrap();
    assert!(
        a_result.is_ok(),
        "chat A's message must eventually succeed: {a_result:?}"
    );
    assert!(
        a_elapsed >= std::time::Duration::from_millis(250),
        "sanity: chat A really did pay the spawn delay ({a_elapsed:?})"
    );
    // B finished (well) before A did — the actual head-of-line proof.
    assert!(b_elapsed < a_elapsed);
}

/// v0.8.x (concurrency review §4.1 P1) — two RAPID messages from the SAME
/// brand-new chat (no session yet) must spawn exactly ONE session, not
/// two: `SpawnClaims`'s per-chat single-flight serializes the racing
/// `handle_message_shared` calls so the loser observes the session the
/// winner just created instead of spawning a duplicate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handle_message_shared_does_not_double_spawn_for_concurrent_first_messages() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi).with_start_delay(std::time::Duration::from_millis(80)),
    );
    let mut gw = Gateway::new(fake.clone(), "alpha", tmp.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(tx);
    let gateway = Arc::new(tokio::sync::Mutex::new(gw));

    let mut tasks = Vec::new();
    for i in 0..2 {
        let gw = Arc::clone(&gateway);
        tasks.push(tokio::spawn(async move {
            Gateway::handle_message_shared(
                gw,
                "telegram",
                "chat-new",
                "carol",
                None,
                &format!("m-{i}"),
                &format!("msg {i}"),
                &[],
                None,
            )
            .await
        }));
    }
    for t in tasks {
        let r = t.await.unwrap();
        assert!(r.is_ok(), "both racing first messages must succeed: {r:?}");
    }

    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        1,
        "exactly one session must be spawned for two racing first messages on the same chat"
    );
    assert_eq!(
        gateway.lock().await.session_views().len(),
        1,
        "exactly one session must be live"
    );
    // Neither message was silently dropped — both landed as turns on the
    // one session that got spawned.
    assert_eq!(
        fake.submissions.lock().await.len(),
        2,
        "both messages must have been submitted as turns"
    );
}

/// v0.8.7 review-fix (R-M3) — `session_resolve(sid).project` is the value
/// the daemon gate uses to enforce same-project scope. Confirm it reports
/// the project a session was created in (so a project-A caller can be told
/// a project-B sid is out of scope).
#[tokio::test]
async fn session_resolve_reports_owning_project_for_scope_check() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let beta_dir = tempfile::TempDir::new().unwrap();
    gateway.register_project("beta", beta_dir.path());
    let sa = gateway
        .create_session_api(
            "alpha".into(),
            "cto".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let sb = gateway
        .create_session_api(
            "beta".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let ra = gateway.session_resolve(&sa).unwrap();
    let rb = gateway.session_resolve(&sb).unwrap();
    assert_eq!(ra.project, "alpha");
    assert_eq!(rb.project, "beta");
    // v0.8.8 F1 (acceptance c) — the resolve also carries the vendor.
    assert_eq!(ra.vendor, "pi");
    assert_eq!(rb.vendor, "pi");
}

/// v0.8.7 review-fix (R-M6) — creating a session for a role with no
/// `.claude/agents/<role>.md` (in a project whose agents dir DOES exist, so
/// the test-dir exemption doesn't apply) fails with a typed
/// [`RoleNotFound`], NOT a generic error. The web create handler downcasts
/// this to a 422 instead of a 500.
#[tokio::test]
async fn create_session_unknown_role_is_role_not_found() {
    let tmp = tempfile::TempDir::new().unwrap();
    // Real patele project shape: a `.claude/agents/` dir that holds `cto`
    // but NOT the role we'll request. The dir's existence flips
    // `ensure_role_exists` into strict mode.
    let agents = tmp.path().join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("cto.md"),
        "---\nname: cto\ndescription: x\n---\nbody\n",
    )
    .unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let err = gateway
        .create_session_api(
            "alpha".into(),
            "no-such-role".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .expect_err("unknown role must error");
    let typed = err.downcast_ref::<RoleNotFound>();
    assert!(
        typed.is_some(),
        "error must downcast to RoleNotFound (so the web layer can 422), got: {err:#}"
    );
    assert_eq!(typed.unwrap().role, "no-such-role");
    // A seeded role in the SAME project still creates fine (not a blanket
    // reject of every create once the agents dir exists).
    assert!(gateway
        .create_session_api(
            "alpha".into(),
            "cto".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .is_ok());
}

/// V0.8.6 W5b — `create_session_api` is idempotent on (project, role):
/// a duplicate call reuses the existing pane / session id rather than
/// spawning a second thread over the same transcript (same dedup `/new`
/// relies on).
#[tokio::test]
async fn gateway_resource_api_create_mints_distinct_sids() {
    // v0.8.8 F1 — create_session_api no longer dedups on (project, role):
    // two creates of the same role mint two DISTINCT sids, each backed by
    // its own pane/pump. The web/cto "spawn another reviewer" flow relies
    // on this (and the agent tool description was updated to
    // "always mints a new sid").
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let a = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    let b = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_ne!(
        a, b,
        "F1: same (project, role) must mint distinct sids, not reuse one"
    );
    assert_eq!(
        gateway.session_views().len(),
        2,
        "two independent sessions tracked"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "each session spawns its own pane"
    );
}

#[tokio::test]
async fn new_command_defaults_to_skip() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    assert_eq!(
        fake.spawn_modes.lock().await.as_slice(),
        &[PermissionMode::Skip],
        "absent trailing token ⇒ skip"
    );
    assert_eq!(gateway.session_views()[0].permission_mode, "skip");
}

#[tokio::test]
async fn new_command_rejects_extra_bare_token() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    // A bad trailing token is a command error (surfaces the typo); no
    // session is spawned.
    let res = gateway
        .handle_command(
            &ChatKey::new("mock", "chat-1", "alice"),
            "/new pi reviewer bogus",
        )
        .await;
    assert!(res.is_err(), "a second bare role token must be rejected");
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        0,
        "no spawn on bad token"
    );
}

/// v0.8.8 F1 — `session_sid_for(sid)` confirms a HITL-firing sid maps to a
/// live tracked session (for the approval prompt label). Post-dedup the sid
/// is the only safe identity (the firing session reports its own
/// `PATELE_CHAT_SID`); an untracked sid is `None`.
#[tokio::test]
async fn session_sid_for_maps_project_role_to_sid() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(gateway.session_sid_for(&sid), Some(sid.sid.clone()));
    assert_eq!(gateway.session_sid_for("s99"), None);
}

/// v0.8.8 F1 — `reply_target_for(sid)` resolves a live session's reply
/// target from the in-memory map, with NO on-disk registry involved. After
/// a `/new` + a driving message the session's `reply_to` points at the chat
/// that last drove it, so an outbound `chat_send_file` can deliver back to
/// that chat without a prior `chat_register_bot`. Keyed by sid (the firing
/// session reports its own `PATELE_CHAT_SID`).
#[tokio::test]
async fn reply_target_for_resolves_live_session_without_registry() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    // Create + drive a session from a specific chat (sets reply_to → chat).
    gateway
        .handle_text("telegram", "chat-99", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("telegram", "chat-99", "alice", "hello")
        .await
        .unwrap();
    // First (only) session is deterministically s1.
    let sid = gateway.session_views()[0].sid.clone();
    // The live target is the driving chat — resolved purely from memory.
    assert_eq!(
        gateway.reply_target_for(&sid),
        Some(ReplyTarget {
            channel: "telegram".to_string(),
            chat_id: "chat-99".to_string(),
            thread_ts: None,
        })
    );
    // An untracked sid → None (caller falls back to registry).
    assert_eq!(gateway.reply_target_for("s99"), None);
}

/// v0.8.7 (FIX-2) — when the project HAS a `.claude/agents/` dir, a create
/// path that names a role with no `<role>.md` is rejected fast (no session
/// created, no dead pane), while a seeded role succeeds. This is the web
/// `assistant`-default bug: an undefined agent must never spawn.
#[tokio::test]
async fn create_session_rejects_unseeded_role_when_agents_dir_present() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    // Real project dir WITH an agents dir → strict validation applies.
    let proj = tempfile::TempDir::new().unwrap();
    seed_role(proj.path(), "cto");
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    // Unseeded role → fail fast, nothing spawned, no session tracked.
    let err = gateway
        .create_session_api(
            "alpha".into(),
            "assistant".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("assistant.md"),
        "clear hint expected; got: {msg}"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        0,
        "no spawn on bad role"
    );
    assert!(
        gateway.session_views().is_empty(),
        "rejected role must not appear in session ls"
    );

    // Seeded role → ok.
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "cto".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(sid, "s1");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
}

/// v0.8.8 F2 — an EMPTY role is explicit "roleless" (bare pi reads the
/// project's own `CLAUDE.md`), NOT a typo: `create_session_api` returns
/// `Ok(sid)` even when the project HAS a `.claude/agents/` dir (the strict
/// path that rejects a non-empty unseeded role). This is the mirror of
/// `create_session_unknown_role_is_role_not_found` for the empty case.
/// Also confirms the handle falls back to the sid (never empty, so @handle
/// addressing can't collide / mis-match).
#[tokio::test]
async fn create_session_empty_role_is_ok() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    // Real project dir WITH an agents dir → strict validation applies to a
    // non-empty role; an EMPTY role must still slip through (roleless).
    let proj = tempfile::TempDir::new().unwrap();
    seed_role(proj.path(), "cto");
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .expect("empty role (roleless) must create Ok, not RoleNotFound");
    assert_eq!(sid, "s1");
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        1,
        "roleless still spawns"
    );

    // The session is tracked with an EMPTY role label …
    let views = gateway.session_views();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].role, "", "roleless session reports an empty role");
    // … but the handle fell back to the sid (non-empty), so @handle routing
    // resolves it deterministically and never collides on "".
    assert_eq!(
        gateway.session_by_handle(&web_api_chat(), &sid),
        Some(sid.sid.clone()),
        "roleless handle must fall back to the sid (addressable, non-empty)"
    );
}

/// v0.8.7 (FIX-2) — the test-dir exemption: a bare project dir with NO
/// `.claude/agents/` dir (the gateway's many fake-adapter tests) skips
/// persona validation so routing tests don't have to scaffold a role tree.
#[tokio::test]
async fn create_session_skips_validation_without_agents_dir() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "anything".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(sid, "s1");
}

/// v0.8.20 — `request_im_reload` is the web/CLI → daemon nudge that makes a
/// newly-saved IM bot token apply WITHOUT a restart: it signals the daemon's
/// reload task to rebuild the credential-driven channels. Locks the two-state
/// contract the `config/im/*` handlers depend on — a safe no-op `false` on
/// the standalone path (no trigger wired), and a delivered signal + `true`
/// once the daemon wires its trigger. Regression guard for the bug where a
/// web-saved token silently required `patele stop && start`.
#[tokio::test]
async fn request_im_reload_signals_only_when_trigger_wired() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gw = Gateway::new(fake, "alpha", proj.path());
    // Standalone (no daemon): a reload request is a safe no-op, never panics.
    assert!(
        !gw.request_im_reload(),
        "no trigger wired ⇒ false (standalone/test path)"
    );
    // Daemon path: wiring the trigger makes a request deliver a real signal.
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    gw.set_im_reload_trigger(tx);
    assert!(
        gw.request_im_reload(),
        "trigger wired ⇒ true (signal accepted)"
    );
    assert!(
        rx.try_recv().is_ok(),
        "the daemon's reload task actually received the nudge"
    );
}

/// v0.8.7 W1 — `session_resolve` is the collect-side accessor: it maps a
/// gateway sid to the role + absolute project_dir a collector tails for
/// `.patele/chat/<role>/turns.jsonl`. End-to-end with the real fake: spawn
/// a session, submit a turn, then resolve the sid and read back the child's
/// answer from a turns.jsonl mirror (the exact pipeline `agent_read`
/// runs daemon-side). Unknown sid → None (→ tool error at the edge).
#[tokio::test]
async fn gateway_session_resolve_then_collect_child_turns() {
    use patele_harness::execution::turns_mirror::{append_turn, read_all_turns, TurnRecord};

    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    // The default project "alpha" points at the sandbox dir so the
    // collect-side turns.jsonl write stays inside the tempdir.
    let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir.clone());

    // cto spawns a work-role session + dispatches a task (gateway-driven
    // half of agent / agent).
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(sid, "s1");
    let _turn = gateway
        .submit_to_sid(&sid, "review the diff".into())
        .await
        .unwrap();

    // agent_read resolves the sid → role + project_dir, then tails
    // the patele-owned mirror. Unknown sid is None.
    assert!(gateway.session_resolve("s99").is_none());
    let resolved = gateway.session_resolve(&sid).expect("known sid resolves");
    assert_eq!(resolved.sid, "s1");
    assert_eq!(resolved.role, "reviewer");
    assert_eq!(resolved.project, "alpha");
    assert_eq!(resolved.project_dir, project_dir);
    // v0.8.8 F1 (acceptance c) — session_resolve now carries the vendor so
    // a collector / API can label the session without a second lookup.
    assert_eq!(resolved.vendor, "pi");

    // Simulate the child's answer being mirrored to turns.jsonl (in
    // production the event pump's turns writer does this; the collect tool
    // only READS it). v0.8.8 F1 — the mirror is keyed by the session sid,
    // NOT the role (BUG-3 root: reading by role bled same-role histories).
    append_turn(
        &resolved.project_dir,
        &resolved.sid,
        &TurnRecord {
            exec_turn_id: None,
            turn_id: "t1".into(),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: resolved.role.clone(),
            user: "review the diff".into(),
            assistant: "LGTM, two nits inline.".into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();

    let turns = read_all_turns(&resolved.project_dir, &resolved.sid).unwrap();
    // v0.8.8 bug3 — submit_to_sid also mirrors the user prompt, so the
    // manually-simulated answer ("t1") is one of (at least) two records;
    // find it by turn_id rather than asserting a single-record file.
    let answer = turns
        .iter()
        .find(|t| t.turn_id == "t1")
        .expect("the simulated answer turn is present");
    assert_eq!(answer.assistant, "LGTM, two nits inline.");
}

/// Clickable project picker: on a channel the daemon reported as
/// button-capable (Telegram here), `/projects` is delivered as a header +
/// one inline "switch" button per project (`nav:cd:<slug>`), so the
/// command returns NO inline reply (the buttons ride the event sink).
/// Non-button channels (the test mock, web, chat) keep the plain slug list.
#[tokio::test]
async fn telegram_projects_delivers_switch_buttons() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway.register_project("beta", proj.path());
    gateway.bind_channel_buttons("telegram", true);
    let mut events = gateway.subscribe_events();

    // Telegram → the reply is empty; the list + buttons arrive as an Answer.
    let replies = gateway
        .handle_text("telegram", "chat-1", "alice", "/projects")
        .await
        .unwrap();
    assert!(
        replies.is_empty(),
        "a button-capable /projects returns no inline reply: {replies:?}"
    );
    let ev = recv_answer(&mut events).await;
    assert!(ev.content.contains("项目"), "header: {}", ev.content);
    let datas: Vec<&str> = ev.options.iter().map(|o| o.data.as_str()).collect();
    assert!(datas.contains(&"nav:cd:alpha"), "options: {datas:?}");
    assert!(datas.contains(&"nav:cd:beta"), "options: {datas:?}");
    // The current project is marked with ✓ (default project = alpha).
    assert!(
        ev.options
            .iter()
            .any(|o| o.data == "nav:cd:alpha" && o.label.starts_with('✓')),
        "current project marked: {:?}",
        ev.options
    );

    // The mock channel has no buttons → the bare newline slug list, verbatim.
    let mock = gateway
        .handle_text("mock", "chat-2", "bob", "/projects")
        .await
        .unwrap();
    assert_eq!(mock, vec!["alpha\nbeta"]);
}

/// Buttons are the provider's capability, not a platform name: a threaded
/// channel the daemon reported as button-capable (chat) gets the project
/// picker as buttons IN the thread the command came from, and a tapped
/// `nav:cd:` switches the conversation's project; once the capability is
/// withdrawn the same command is a plain list again.
#[tokio::test]
async fn a_button_capable_threaded_channel_gets_a_clickable_picker() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway.register_project("beta", proj.path());
    gateway.bind_channel_buttons("slack", true);
    let mut events = gateway.subscribe_events();

    let replies = gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("100.1"),
            "100.1",
            "/projects",
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(
        replies.is_empty(),
        "picker rides the event sink: {replies:?}"
    );
    let ev = recv_answer(&mut events).await;
    assert_eq!(ev.channel, "slack");
    assert_eq!(
        ev.thread_ts.as_deref(),
        Some("100.1"),
        "in the command's thread"
    );
    assert!(
        ev.options.iter().any(|o| o.data == "nav:cd:beta"),
        "options: {:?}",
        ev.options
    );

    let tap = ChoiceReply {
        data: "nav:cd:beta".into(),
    };
    gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("100.1"),
            "100.1",
            "",
            &[],
            Some(&tap),
        )
        .await
        .unwrap();
    let other_thread = ChatKey::new("slack", "C1", "U1").with_thread(Some("200.2"));
    assert_eq!(
        gateway.current_project.get(&other_thread),
        Some("beta".to_string()),
        "the tap switched the conversation's project"
    );

    gateway.bind_channel_buttons("slack", false);
    let replies = gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("300.3"),
            "300.3",
            "/projects",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(replies, vec!["alpha\nbeta"]);
}

/// Buttons over typing: on a button-capable channel a command's next step
/// is a row of buttons (a session's controls, the menu) instead of a
/// `→ /status` footer, and an `act:` tap runs the whitelisted command it
/// stands for exactly as if it were typed.
#[tokio::test]
async fn next_steps_are_buttons_and_a_tap_runs_the_command() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway.bind_channel_buttons("slack", true);
    let mut events = gateway.subscribe_events();
    // `/help` → the main menu, no footer.
    let replies = gateway
        .handle_message("slack", "C1", "U1", Some("1.1"), "1.1", "/help", &[], None)
        .await
        .unwrap();
    assert!(replies.is_empty(), "rides the sink: {replies:?}");
    let ev = recv_answer(&mut events).await;
    let menu: Vec<&str> = ev.options.iter().map(|o| o.data.as_str()).collect();
    assert_eq!(
        menu,
        vec!["act:projects", "act:sessions", "act:status", "act:new:pi"]
    );

    // A tap on `＋ pi` is `/new pi`, in the thread it was tapped in.
    let tap = |data: &str| ChoiceReply { data: data.into() };
    gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("1.1"),
            "1.1",
            "",
            &[],
            Some(&tap("act:new:pi")),
        )
        .await
        .unwrap();
    let thread = ChatKey::new("slack", "C1", "U1").with_thread(Some("1.1"));
    let sid = gateway
        .current_session
        .get(&thread)
        .expect("the tap created a session");
    assert_eq!(gateway.sessions[&sid].vendor, AgentVendor::Pi);
    // …and its receipt carries the session's controls instead of a footer.
    let ev = recv_answer(&mut events).await;
    assert!(ev.content.contains(&sid), "receipt: {}", ev.content);
    assert!(
        !ev.content.contains("→ /status"),
        "no typed footer: {}",
        ev.content
    );
    let controls: Vec<&str> = ev.options.iter().map(|o| o.data.as_str()).collect();
    assert_eq!(
        controls,
        vec![
            "act:status",
            "act:model",
            "act:effort",
            "act:sessions",
            "act:projects",
            "act:interrupt"
        ]
    );
    assert_eq!(ev.thread_ts.as_deref(), Some("1.1"));

    // Only whitelisted actions run; session actions need a session.
    let refused = gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("1.1"),
            "1.1",
            "",
            &[],
            Some(&tap("act:stop s1")),
        )
        .await
        .unwrap();
    assert!(refused[0].contains("unknown action"), "{refused:?}");
    let starts = fake.starts.load(Ordering::SeqCst);
    let empty = gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("9.9"),
            "9.9",
            "",
            &[],
            Some(&tap("act:model")),
        )
        .await
        .unwrap();
    assert!(empty[0].contains("没有会话"), "{empty:?}");
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        starts,
        "a model tap in a thread without a session spawns nothing"
    );

    // A channel without buttons keeps the typed footer.
    let plain = gateway
        .handle_text("mock", "chat-9", "bob", "/new pi")
        .await
        .unwrap();
    assert!(plain[0].contains("→ /status"), "{plain:?}");
}

/// A message typed at the CHANNEL level of conversation `C1` (no thread).
async fn say_at_channel(gw: &mut Gateway, text: &str) -> Vec<String> {
    gw.handle_message("slack", "C1", "U1", None, "c", text, &[], None)
        .await
        .unwrap()
}

/// A button tapped on a channel-level (top-level) message of `C1`.
async fn tap_at_channel(gw: &mut Gateway, data: &str) -> Vec<String> {
    let reply = ChoiceReply { data: data.into() };
    gw.handle_message("slack", "C1", "U1", None, "m", "", &[], Some(&reply))
        .await
        .unwrap()
}

/// At the channel level of a channel that threads sessions, `/new` does
/// not start a session in the command's place: it PRESETS the next one
/// (the reply says so, visibly), and the next top-level message starts it
/// in its own thread — that message is the thread's opening line. `/use`
/// presets continuing a session the same way; `/cd` adopts nothing there.
#[tokio::test]
async fn channel_level_commands_preset_the_next_session() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway.bind_channel_threads("slack", true);
    let reply = say_at_channel(&mut gateway, "/new pi model=gpt-6 effort=high").await;
    assert!(
        reply[0].contains("下一个会话:pi · gpt-6 · high · 项目 alpha"),
        "{reply:?}"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        0,
        "presetting spawns nothing"
    );
    let bad = gateway
        .handle_message("slack", "C1", "U1", None, "c", "/new pi modle=x", &[], None)
        .await;
    assert!(bad.is_err(), "a typo answers at once");

    // The next top-level message starts the preset session in ITS thread.
    gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("5.5"),
            "5.5",
            "fix the login bug",
            &[],
            None,
        )
        .await
        .unwrap();
    let thread = ChatKey::new("slack", "C1", "U1").with_thread(Some("5.5"));
    let sid = gateway
        .current_session
        .get(&thread)
        .expect("bound to the thread");
    assert_eq!(gateway.sessions[&sid].vendor, AgentVendor::Pi);
    assert_eq!(
        fake.spawn_tunings.lock().await.clone(),
        vec![(Some("gpt-6".to_string()), Some("high".to_string()))]
    );
    let last = fake.submissions.lock().await.last().cloned().unwrap();
    assert!(
        last.1.contains("fix the login bug"),
        "the message is the first turn"
    );

    // A preset is used once: the next new thread gets the default again.
    gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("6.6"),
            "6.6",
            "another task",
            &[],
            None,
        )
        .await
        .unwrap();
    let second = ChatKey::new("slack", "C1", "U1").with_thread(Some("6.6"));
    let second_sid = gateway.current_session.get(&second).unwrap();
    assert_eq!(gateway.sessions[&second_sid].vendor, AgentVendor::Pi);

    // `/use` presets continuing a session: the next message moves it.
    let reply = say_at_channel(&mut gateway, "/use s1").await;
    assert!(reply[0].contains("下一条消息继续 s1"), "{reply:?}");
    gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("7.7"),
            "7.7",
            "carry on",
            &[],
            None,
        )
        .await
        .unwrap();
    let third = ChatKey::new("slack", "C1", "U1").with_thread(Some("7.7"));
    assert_eq!(gateway.current_session.get(&third), Some("s1".to_string()));
    assert_eq!(gateway.current_session.get(&thread), None, "s1 moved here");

    // `/cd` at the channel level switches the project, adopting nothing.
    let reply = say_at_channel(&mut gateway, "/cd alpha").await;
    assert!(
        reply[0].contains("next message starts a session there"),
        "{reply:?}"
    );
    assert_eq!(
        gateway
            .current_session
            .get(&ChatKey::new("slack", "C1", "U1")),
        None
    );

    // A single-stream chat is unchanged: `/new` starts a session at once.
    let starts = fake.starts.load(Ordering::SeqCst);
    gateway
        .handle_text("telegram", "42", "bob", "/new pi")
        .await
        .unwrap();
    assert_eq!(fake.starts.load(Ordering::SeqCst), starts + 1);
}

/// The channel menu offers the next session's harness + model as taps:
/// 🧠 → a harness → its models (catalog) → a preset, without typing.
#[tokio::test]
async fn the_channel_menu_presets_a_model_by_tapping() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway.bind_channel_threads("slack", true);
    gateway.bind_channel_buttons("slack", true);
    let mut events = gateway.subscribe_events();
    gateway
        .handle_message("slack", "C1", "U1", None, "m", "/help", &[], None)
        .await
        .unwrap();
    let menu = recv_answer(&mut events).await;
    let menu: Vec<&str> = menu.options.iter().map(|o| o.data.as_str()).collect();
    assert_eq!(
        menu,
        vec!["act:projects", "act:preset", "act:sessions", "act:status"]
    );

    // Single-vendor fork: the preset tap lands on the pi model list
    // directly — there is no harness step in between.
    tap_at_channel(&mut gateway, "act:preset").await;
    let models = recv_answer(&mut events).await;
    assert_eq!(models.options[0].data, "act:new:pi", "default model first");

    tap_at_channel(&mut gateway, "act:new:pi:gpt-6").await;
    let preset = recv_answer(&mut events).await;
    assert!(
        preset.content.contains("下一个会话:pi · gpt-6"),
        "{}",
        preset.content
    );
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    let again: Vec<&str> = preset.options.iter().map(|o| o.data.as_str()).collect();
    assert_eq!(
        again,
        vec!["act:preset", "act:projects"],
        "change it again by tapping"
    );

    // A stale multi-vendor keyboard button is refused honestly.
    let stale = gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            None,
            "m",
            "",
            &[],
            Some(&ChoiceReply {
                data: "act:preset:codex".into(),
            }),
        )
        .await
        .unwrap();
    assert!(stale[0].contains("unknown vendor: codex"), "{stale:?}");
}

/// After a model, the menu asks for its reasoning effort: the model's own
/// declared levels when it has them, else the vendor's ladder (the web
/// composer's rule). A model set that declares no effort axis at all
/// presets at once, and "default" wires nothing. Every tap lands in the
/// same preset a typed `/new pi model= effort=` makes — model ids with a
/// `:` included.
#[tokio::test]
async fn the_channel_menu_asks_for_effort_after_the_model() {
    use patele_core::model_catalog::{record_vendor_models_in, CatalogModel};
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let paths = PatelePaths {
        root: proj.path().join("home"),
        projects_root: proj.path().join("projects"),
    };
    let model = |id: &str, efforts: &[&str]| CatalogModel {
        id: id.to_string(),
        display_name: None,
        efforts: efforts.iter().map(|e| e.to_string()).collect(),
    };
    // A vendor whose models declare no effort axis at all presets at once.
    record_vendor_models_in(&paths.root, "pi", "test", vec![model("plain", &[])]).unwrap();
    gateway.enable_project_creation(paths.clone());
    gateway.bind_channel_threads("slack", true);
    gateway.bind_channel_buttons("slack", true);
    let mut events = gateway.subscribe_events();
    let data =
        |ev: &GatewayEvent| -> Vec<String> { ev.options.iter().map(|o| o.data.clone()).collect() };

    tap_at_channel(&mut gateway, "act:preset").await;
    let models = recv_answer(&mut events).await;
    assert_eq!(
        data(&models),
        vec!["act:new:pi", "act:new:pi:plain"],
        "no effort axis, no extra question"
    );

    // The full set: the model list leads on to the effort step for every
    // model — a model without its own levels falls back to the vendor's
    // ladder (see below).
    record_vendor_models_in(
        &paths.root,
        "pi",
        "test",
        vec![
            model("gpt-6", &["low", "high"]),
            model("mini", &["minimal"]),
            model("plain", &[]),
            model("ollama:llama3", &["low"]),
        ],
    )
    .unwrap();
    tap_at_channel(&mut gateway, "act:preset").await;
    let models = recv_answer(&mut events).await;
    assert_eq!(
        data(&models),
        vec![
            "act:effort:pi",
            "act:effort:pi:gpt-6",
            "act:effort:pi:mini",
            "act:effort:pi:plain",
            "act:effort:pi:ollama:llama3",
        ]
    );

    // A model's own levels win; "default effort" comes first and wires none.
    tap_at_channel(&mut gateway, "act:effort:pi:gpt-6").await;
    let efforts = recv_answer(&mut events).await;
    assert!(efforts.content.contains("gpt-6"), "{}", efforts.content);
    assert_eq!(
        data(&efforts),
        vec![
            "act:new:pi:gpt-6",
            "act:new-effort:low:pi:gpt-6",
            "act:new-effort:high:pi:gpt-6",
        ]
    );
    // A model that declares none falls back to the vendor's ladder (the
    // union of what its models declared); the default model does too.
    for pick in ["act:effort:pi:plain", "act:effort:pi"] {
        tap_at_channel(&mut gateway, pick).await;
        let efforts = recv_answer(&mut events).await;
        let levels: Vec<String> = data(&efforts)
            .iter()
            .skip(1)
            .map(|d| d.split(':').nth(2).unwrap().to_string())
            .collect();
        assert_eq!(levels, vec!["low", "high", "minimal"], "{pick}");
    }

    // The tap presets exactly what typing it would — then the first
    // message spawns with both.
    tap_at_channel(&mut gateway, "act:new-effort:high:pi:gpt-6").await;
    let preset = recv_answer(&mut events).await;
    assert!(
        preset.content.contains("下一个会话:pi · gpt-6 · high"),
        "{}",
        preset.content
    );
    gateway
        .handle_message("slack", "C1", "U1", Some("5.5"), "5.5", "hi", &[], None)
        .await
        .unwrap();
    assert_eq!(
        fake.spawn_tunings.lock().await.clone(),
        vec![(Some("gpt-6".to_string()), Some("high".to_string()))]
    );

    // The spawn announced itself; drop that so the next Answer is ours.
    while events.try_recv().is_ok() {}

    // A model id containing `:` survives the round trip; "default effort"
    // presets the model alone.
    tap_at_channel(&mut gateway, "act:new-effort:low:pi:ollama:llama3").await;
    let preset = recv_answer(&mut events).await;
    assert!(
        preset
            .content
            .contains("下一个会话:pi · ollama:llama3 · low"),
        "{}",
        preset.content
    );
    tap_at_channel(&mut gateway, "act:new:pi:gpt-6").await;
    let preset = recv_answer(&mut events).await;
    assert!(
        preset.content.contains("下一个会话:pi · gpt-6 · 项目"),
        "no effort facet: {}",
        preset.content
    );

    // A malformed effort button is refused, not guessed at.
    assert_eq!(button_action_command("new-effort:high"), None);
    assert_eq!(button_action_command("new-effort::pi"), None);
    assert_eq!(button_action_command("new-effort:hi gh:pi"), None);
}

/// A thread whose first plain message spawns its session opens with a
/// header carrying that session's controls — in that thread.
#[tokio::test]
async fn a_new_thread_session_opens_with_its_controls() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway.bind_channel_buttons("slack", true);
    let mut events = gateway.subscribe_events();
    gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("7.7"),
            "7.7",
            "fix the bug",
            &[],
            None,
        )
        .await
        .unwrap();
    let ev = recv_answer(&mut events).await;
    assert!(
        ev.content.starts_with("🧵 会话 s1"),
        "header: {}",
        ev.content
    );
    assert_eq!(ev.thread_ts.as_deref(), Some("7.7"));
    let controls: Vec<&str> = ev.options.iter().map(|o| o.data.as_str()).collect();
    assert_eq!(
        controls,
        vec![
            "act:status",
            "act:model",
            "act:effort",
            "act:sessions",
            "act:projects",
            "act:interrupt"
        ]
    );

    // A single-stream chat gets no header.
    gateway.bind_channel_buttons("telegram", true);
    gateway
        .handle_text("telegram", "42", "bob", "hello")
        .await
        .unwrap();
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok()).any(|e| e.content.starts_with("🧵 会话")),
        "no header outside a thread"
    );
}

/// Clickable session picker: on Telegram, `/sessions` is delivered as the
/// usual text list PLUS one inline "switch" button per live session
/// (`nav:use:<sid>`), so the command returns no inline reply. The mock
/// channel still gets the plain-text list (regression guard).
#[tokio::test]
async fn telegram_sessions_delivers_switch_buttons() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway.bind_channel_buttons("telegram", true);
    gateway
        .handle_text("telegram", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    let mut events = gateway.subscribe_events();
    let replies = gateway
        .handle_text("telegram", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert!(
        replies.is_empty(),
        "a button-capable /sessions returns no inline reply: {replies:?}"
    );
    let ev = recv_answer(&mut events).await;
    assert!(ev.content.contains("s1"), "list text: {}", ev.content);
    assert_eq!(
        ev.options
            .iter()
            .map(|o| o.data.as_str())
            .collect::<Vec<_>>(),
        vec!["nav:use:s1"],
    );

    // Mock channel = plain text list, unchanged.
    gateway
        .handle_text("mock", "chat-2", "bob", "/new pi reviewer")
        .await
        .unwrap();
    let mock = gateway
        .handle_text("mock", "chat-2", "bob", "/sessions")
        .await
        .unwrap();
    assert_eq!(mock.len(), 1);
    assert!(mock[0].contains("s2 pi"), "{}", mock[0]);
}

/// Picker buttons are `sid vendor (title)` (sid → vendor → title), a `✓`
/// marking the current session. The ROLE is NOT on the button (it stays on
/// the information-rich text rows). Tail-padding stays visual-only so
/// Telegram left-aligns the variable-width labels.
#[tokio::test]
async fn session_picker_labels_carry_sid_vendor_and_title() {
    use unicode_width::UnicodeWidthStr;
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    // One roleless untitled session + one titled session: the untitled
    // button is `sid vendor`, the titled one appends its (title).
    gateway
        .handle_text("telegram", "chat-1", "alice", "/new pi")
        .await
        .unwrap();
    gateway
        .handle_text("telegram", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .rename_session("s2", "A long review title")
        .await
        .unwrap();
    let chat = ChatKey::new("telegram", "chat-1", "alice");
    let opts = gateway.session_switch_options(&chat, false);
    assert_eq!(opts.len(), 2, "{opts:?}");
    let s1 = opts.iter().find(|o| o.id == "s1").unwrap();
    let s2 = opts.iter().find(|o| o.id == "s2").unwrap();
    let s1_text = s1.label.trim_end_matches('\u{2800}');
    let s2_text = s2.label.trim_end_matches('\u{2800}');
    // Untitled → `sid vendor`; titled + current → `✓ sid vendor (title)`.
    // Vendor is lowercase (`vendor_str`); this fork spawns pi only.
    assert_eq!(s1_text, "s1 pi");
    assert_eq!(s2_text, "✓ s2 pi (A long review title)");
    for label in [s1_text, s2_text] {
        assert!(
            !label.contains("reviewer"),
            "no role on the button: {label:?}"
        );
    }
    // Both labels padded to the same display width, with braille blanks.
    assert_eq!(
        s1.label.as_str().width(),
        s2.label.as_str().width(),
        "equal width: {opts:?}"
    );
    assert!(
        s1.label.ends_with('\u{2800}'),
        "shorter row is tail-padded: {:?}",
        s1.label
    );
}

/// A verbose title is clipped to `SESSION_BUTTON_TITLE_MAX_COLS` display
/// columns (ellipsis included) so one long title can't widen every button.
#[tokio::test]
async fn session_picker_title_is_width_capped() {
    use unicode_width::UnicodeWidthStr;
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway
        .handle_text("telegram", "chat-1", "alice", "/new pi")
        .await
        .unwrap();
    let long = "A really really long session title that keeps going";
    gateway.rename_session("s1", long).await.unwrap();
    let chat = ChatKey::new("telegram", "chat-1", "alice");
    let opts = gateway.session_switch_options(&chat, false);
    let label = opts[0].label.trim_end_matches('\u{2800}');
    let title = label
        .split_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .expect("titled button label");
    assert!(
        title.ends_with('…'),
        "clipped title ends with an ellipsis: {title:?}"
    );
    assert!(
        title.width() <= SESSION_BUTTON_TITLE_MAX_COLS,
        "within cap: {title:?}"
    );
    assert!(
        long.starts_with(title.trim_end_matches('…')),
        "prefix of the real title"
    );
}

/// `/sessions` text rows START with the sid and carry NO activity dot
/// (🟢/🟡/🟠/🔴/⚪) or leading `[vendor]` tag — those lived on the text row
/// pre-cleanup; activity now lives only on `/status`, and the vendor is
/// still readable from the `:{vendor}:` colon field.
#[tokio::test]
async fn gateway_sessions_text_rows_start_with_sid_and_have_no_activity_dot() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    let listing = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    let row = listing[0].split('\n').nth(1).expect("a session row");
    assert!(row.starts_with("s1 pi"), "row starts with the sid: {row:?}");
    for marker in ["🟢", "🟡", "🟠", "🔴", "⚪", "[claude]"] {
        assert!(
            !listing[0].contains(marker),
            "no activity dot / vendor tag on the text row: {listing:?}"
        );
    }
}

/// Picker-label padding equalizes display width across an option set.
#[test]
fn picker_label_padding_equalizes_display_width() {
    use unicode_width::UnicodeWidthStr;
    // Padding: mixed CJK/Latin rows end up the same display width.
    let mut opts = vec![
        MessageOption {
            weight: Default::default(),
            data: "a".into(),
            label: "▸ s39 · grok · 「当前是什么模型」".into(),
            id: "s39".into(),
        },
        MessageOption {
            weight: Default::default(),
            data: "b".into(),
            label: "▸ s43 · claude · 「Completed the full reques…".into(),
            id: "s43".into(),
        },
    ];
    left_align_option_labels(&mut opts);
    assert_eq!(
        opts[0].label.as_str().width(),
        opts[1].label.as_str().width()
    );
}

/// Tapping a picker button switches project / session through the SAME
/// path `/cd` / `/use` use. A `nav:cd:<slug>` tap moves the current
/// project; a `nav:use:<sid>` tap focuses the session (and moves the
/// current project to that session's).
#[tokio::test]
async fn nav_button_tap_switches_project_and_session() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("telegram", ["chat-1".to_string()]);
    gateway.register_project("beta", proj.path());
    gateway
        .handle_text("telegram", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let chat = ChatKey::new("telegram", "chat-1", "alice");

    // Tap "switch to beta".
    let replies = gateway
        .handle_message(
            "telegram",
            "chat-1",
            "alice",
            None,
            "",
            "",
            &[],
            Some(&ChoiceReply {
                data: "nav:cd:beta".to_string(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        replies,
        vec!["project set to beta (next message starts a session there)\n↓ 本项目会话 → /sessions"]
    );
    assert_eq!(gateway.current_project_for(&chat).as_deref(), Some("beta"));

    // Tap "switch to s1" — focuses s1 and moves the project back to its own
    // (alpha).
    let replies = gateway
        .handle_message(
            "telegram",
            "chat-1",
            "alice",
            None,
            "",
            "",
            &[],
            Some(&ChoiceReply {
                data: "nav:use:s1".to_string(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(replies, vec!["using session s1\n↓ 查看状态 → /status"]);
    assert_eq!(gateway.current_project_for(&chat).as_deref(), Some("alpha"));
    assert_eq!(gateway.current_session.get(&chat), Some("s1".to_string()));

    // A malformed nav payload is benign (never panics / switches).
    let replies = gateway
        .handle_message(
            "telegram",
            "chat-1",
            "alice",
            None,
            "",
            "",
            &[],
            Some(&ChoiceReply {
                data: "nav:bogus".to_string(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(replies, vec!["invalid selection"]);
}

/// `strip_vendor_prefix` drops a leading `{vendor}` + separator from a
/// model id that repeats it (`claude-opus-4-8` → `opus-4-8`), so the
/// compact `/sessions` row (`sid vendor.model…`) doesn't read redundant
/// (`pi.claude-opus-4-8`). A model that does NOT start with the
/// vendor (legacy harness's `gpt-5`), a partial-word false-positive (no separator
/// boundary), and a match that would leave nothing after stripping all
/// pass through unchanged — case-insensitive on the match, but the
/// RETURNED text preserves the model's original casing/content.
#[test]
fn strip_vendor_prefix_drops_only_a_real_separator_bounded_match() {
    assert_eq!(
        strip_vendor_prefix("claude", "claude-opus-4-8[1m]"),
        "opus-4-8[1m]"
    );
    assert_eq!(strip_vendor_prefix("grok", "grok-4.5"), "4.5");
    assert_eq!(strip_vendor_prefix("claude", "Claude-Opus"), "Opus");
    // legacy harness's models (gpt-*) never repeat "legacy harness" — unchanged.
    assert_eq!(
        strip_vendor_prefix("codex", "gpt-5.5-codex"),
        "gpt-5.5-codex"
    );
    // "claudexyz" is a partial-word match, not "pi" + a real
    // separator — must NOT strip.
    assert_eq!(strip_vendor_prefix("claude", "claudexyz"), "claudexyz");
    // Stripping down to nothing falls back to the original.
    assert_eq!(strip_vendor_prefix("claude", "claude"), "claude");
    assert_eq!(strip_vendor_prefix("claude", "claude-"), "claude-");
}

/// P3 — `/sessions` appends each session's model + ctx from
/// `thread_status`. With a `[1m]` model the window is 1M; with no
/// status reported the legacy `id:project:vendor:role` row is unchanged.
#[tokio::test]
async fn gateway_sessions_shows_model_and_context() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    // v0.8.22 P0-3/P0-4 — an isolated tempdir, not the shared literal
    // "/tmp/alpha": `render_sessions` now also scans on-disk `meta.json`
    // history for its "最近结束" section, so a fixed path shared with other
    // tests would leak cross-test session residue into this assertion.
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    // Default status (all-None) → no suffix, legacy row verbatim.
    let bare = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(bare, vec!["📁 当前项目: alpha\ns1 pi"]);

    // Now report a model + effort + usage → suffix appears with the
    // TOTAL window (absolute, via `format_tokens`) + percent — no project
    // slug, no absolute USED count.
    fake.set_status(ThreadStatus {
        generation: None,
        model: Some("claude-opus-4-8[1m]".into()),
        context: Some(ContextUsage::known(
            188_000,
            1_000_000,
            ContextSource::Derived,
        )),
        effort: Some("max".into()),
        goal: None,
        stop_hook_blocks: None,
    })
    .await;
    let with_status = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(
        with_status,
        vec!["📁 当前项目: alpha\ns1 pi.claude-opus-4-8[1m].max.1M(19%)"]
    );

    // A non-[1m] model, no effort, renders against the 200k baseline.
    fake.set_status(ThreadStatus {
        generation: None,
        model: Some("claude-sonnet-4-5".into()),
        effort: None,
        context: Some(ContextUsage::known(
            188_000,
            200_000,
            ContextSource::Derived,
        )),
        goal: None,
        stop_hook_blocks: None,
    })
    .await;
    let baseline = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(
        baseline,
        vec!["📁 当前项目: alpha\ns1 pi.claude-sonnet-4-5.200k(94%)"]
    );
}

/// This fork spawns pi only, so every IM row opens `sid pi` — the same
/// opening as the switch button.
#[tokio::test]
async fn gateway_sessions_im_rows_lead_with_sid_then_vendor() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi")
        .await
        .unwrap();
    let listing = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert!(listing.contains("s1 pi"), "{listing}");
}

/// v0.8.19 `/status` — fleet-health states derive deterministically from
/// the per-session `turn_started_at` / `last_event_at` cells:
/// - no turn in flight (`turn_started_at == None`) ⇒ 🟢 idle.
/// - in flight + a recent event ⇒ 🔵 working (with elapsed).
/// - in flight + last event stale past the idle window ⇒ 🔴 STUCK (matching
///   the watchdog's "silent for a full window" definition).
/// Also asserts model · effort · ctx come from the real `thread_status`,
/// and `ctx —` when no context is reported.
#[tokio::test]
async fn gateway_status_renders_idle_working_stuck() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    // A model + effort + context so the model·effort·ctx tail is exercised.
    fake.set_status(ThreadStatus {
        generation: None,
        model: Some("claude-opus-4-8".into()),
        context: Some(ContextUsage::known(
            410_000,
            1_000_000,
            ContextSource::Derived,
        )),
        effort: Some("max".into()),
        goal: None,
        stop_hook_blocks: None,
    })
    .await;

    // (1) No turn in flight → 🟢 idle (seeded None at construction).
    let idle = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert_eq!(idle.len(), 1, "one message: {idle:?}");
    // /status = the CURRENT session deep view (📍 当前会话), NOT the fleet
    // list. The fake adapter's handle carries no `vendor_uuid` → `resume —`.
    assert!(
        idle[0].contains("📍 🟢 idle"),
        "current-session header: {idle:?}"
    );
    assert!(
        idle[0].contains("\n   pi claude-opus-4-8 · max · reviewer\n"),
        "identity line = harness model · effort · role, together: {idle:?}"
    );
    assert!(
        idle[0].contains("\n   resume —"),
        "resume key on its own line: {idle:?}"
    );
    // Owner req — /status ends by pointing at the full project list with a
    // live count (this gateway has one project, `alpha`), replacing the old
    // `/sessions all` cross-project pointer.
    assert!(
        idle[0].contains("↓ 所有 1 个项目 → /projects"),
        "/status footer points at /projects with a count: {idle:?}"
    );

    // (2) A turn in flight with a RECENT event → 🔵 working.
    let now = Instant::now();
    {
        let s = gateway.sessions.get("s1").expect("session s1");
        *s.turn_started_at.lock().unwrap() = Some(now);
        *s.last_event_at.lock().unwrap() = Some(now);
        *s.latest_activity.lock().unwrap() = Some("read×16·bash×8".to_string());
    }
    let working = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        working[0].contains("📍 🔵 working "),
        "working state: {working:?}"
    );
    assert!(
        working[0].contains("ctx 41%"),
        "ctx still shown: {working:?}"
    );

    // (3) In flight for a full idle window with the turn's own last event
    // just as stale → 🔴 STUCK. Use the SAME threshold the code reads so
    // the test is deterministic against any env-configured window.
    let mut window = gateway_turn_timeout_duration();
    if window.is_zero() {
        window = std::time::Duration::from_secs(300);
    }
    {
        let s = gateway.sessions.get("s1").expect("session s1");
        *s.turn_started_at.lock().unwrap() =
            Some(now - (window + std::time::Duration::from_secs(120)));
        *s.last_event_at.lock().unwrap() =
            Some(now - (window + std::time::Duration::from_secs(60)));
    }
    let stuck = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(stuck[0].contains("📍 🔴 STUCK "), "stuck state: {stuck:?}");
    assert!(stuck[0].contains("silent"), "silent duration: {stuck:?}");

    // (4) A FRESHLY submitted turn whose `last_event_at` still holds the
    // PREVIOUS turn's last event (the pump only writes that cell) must read
    // 🔵 working, not 🔴 STUCK: silence is measured within the turn, so the
    // baseline clamps to the turn's own start.
    {
        let s = gateway.sessions.get("s1").expect("session s1");
        *s.turn_started_at.lock().unwrap() = Some(now);
        *s.last_event_at.lock().unwrap() =
            Some(now - (window + std::time::Duration::from_secs(60)));
    }
    let fresh = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        fresh[0].contains("📍 🔵 working "),
        "a just-submitted turn with a pre-turn stale event is working, not stuck: {fresh:?}"
    );
}

/// GitHub #206 (P1/P2) — the card of a working session said what it RAN
/// and never what it SAID, and a session whose Stop hook refuses to end
/// the turn looked identical to one that had simply gone quiet. Both facts
/// are already in patele's hands: the adapter's bounded narration tail and
/// the transcript's recorded refusals.
#[tokio::test]
async fn gateway_status_reports_what_a_running_turn_said_and_why_it_cannot_stop() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    fake.set_status(ThreadStatus {
        generation: None,
        model: Some("claude-opus-4-8".into()),
        context: None,
        effort: None,
        goal: Some(patele_harness::GoalStatus {
            condition: "all green".into(),
            met: false,
            state: None,
        }),
        stop_hook_blocks: Some(46),
    })
    .await;
    gateway
        .handle_text("mock", "chat-1", "alice", "long job")
        .await
        .unwrap();

    let card = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        card[0].contains("\n   💬 fake: half a migration"),
        "the card carries the running turn's own words: {card:?}"
    );
    assert!(
        card[0]
            .contains("\n   🎯 all green · Stop hook 近 1h 拒停 46 次,turn 无法结束 → /goal clear"),
        "…and why the turn cannot end, with the way out: {card:?}"
    );
}

#[tokio::test]
async fn gateway_status_lists_a_working_direct_child() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", &project_dir);
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    gateway.enable_project_creation(paths.clone());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let child = gateway
        .create_delegated_session(
            "alpha".into(),
            "researcher".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: "s1".into(),
                depth: 0,
                role: "reviewer".into(),
            }),
            Some("delegated investigation".into()),
        )
        .await
        .unwrap()
        .sid;
    let progress = patele_core::progress::build_chat_turn_user_prompt_event(
        "researcher",
        &child,
        "child-turn",
        "investigate",
    );
    patele_core::progress::append_event(&paths.progress_jsonl("alpha"), &progress).unwrap();

    let out = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        out[0].contains("👥 直接子会话:\n      · s2 · pi · 🟡 working · delegated investigation"),
        "working child is visible from its root status: {out:?}"
    );
}

/// The 2026-08-08 report, from the IM end: `/status` showed every child
/// `🟢 idle` while the web console showed the same sessions working. Two
/// independent causes, both of which turned "the reader learned nothing"
/// into a confident green, and both fixed below the surfaces so the peer
/// ends cannot diverge again:
/// (1) one torn line (an interrupted append left a partial multi-byte
///     character) failed the WHOLE progress read, and a read error degrades
///     to "no events" everywhere;
/// (2) with no events for a sid, the classifier claimed `idle` — even for a
///     session the daemon has an OPEN TURN for.
#[tokio::test]
async fn gateway_status_child_stays_working_when_the_stream_is_torn_or_silent() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", &project_dir);
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    gateway.enable_project_creation(paths.clone());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let child = gateway
        .create_delegated_session(
            "alpha".into(),
            "researcher".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: "s1".into(),
                depth: 0,
                role: "reviewer".into(),
            }),
            Some("delegated investigation".into()),
        )
        .await
        .unwrap()
        .sid;

    // (1) The child's turn IS in the stream — followed by a torn append.
    let stream = paths.progress_jsonl("alpha");
    patele_core::progress::append_event(
        &stream,
        &patele_core::progress::build_chat_turn_user_prompt_event(
            "researcher",
            &child,
            "child-turn",
            "investigate",
        ),
    )
    .unwrap();
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&stream)
            .unwrap();
        // `\xef` opens a 3-byte sequence that never completes.
        f.write_all(b"{\"event\":\"note\",\"text\":\"\xef").unwrap();
        f.write_all(b"{\"event\":\"PreToolUse\",\"tool\":\"Bash\"}\n")
            .unwrap();
    }
    let torn = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        torn[0].contains(&format!("· {child} · pi · 🟡 working ·")),
        "a torn line elsewhere in the stream must not blind the child row: {torn:?}"
    );

    // (2) Now the stream tells the reader NOTHING about the child (rotated,
    // unreadable, or simply not yet written) — but the daemon holds an open
    // turn for it. That turn is the honest answer.
    std::fs::write(&stream, b"").unwrap();
    {
        let now = Instant::now();
        let s = gateway.sessions.get(&child).expect("child session");
        *s.turn_started_at.lock().unwrap() = Some(now);
        *s.last_event_at.lock().unwrap() = Some(now);
    }
    let silent = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        silent[0].contains(&format!("· {child} · pi · 🟡 working ·")),
        "an in-flight turn outranks a stream that says nothing: {silent:?}"
    );

    // …and with no open turn, an uninformative stream still reads idle: the
    // fold only ever adds work, it never invents it.
    {
        let s = gateway.sessions.get(&child).expect("child session");
        *s.turn_started_at.lock().unwrap() = None;
    }
    let idle = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        idle[0].contains(&format!("· {child} · pi · 🟢 idle ·")),
        "no open turn ⇒ the file verdict stands: {idle:?}"
    );
}

#[tokio::test]
async fn gateway_status_without_children_keeps_existing_card() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    let out = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert_eq!(
        out,
        vec![format!(
            "🧭 → alpha/s1\n📍 🟢 idle · turn 0\n   pi · reviewer\n   📁 {}\n   resume —\n   ↓ 所有 1 个项目 → /projects",
            proj.path().display()
        )]
    );
}

/// v0.8.19 `/status` — a roleless session shows `—` for the role, and a
/// session whose adapter reports no context shows `ctx —` (deterministic,
/// never fabricated). Default (all-None) status → model `—`, effort `—`.
#[tokio::test]
async fn gateway_status_roleless_and_no_context() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    // Roleless: `/new pi` with no role token.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi")
        .await
        .unwrap();
    let out = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        out[0].contains("📍 🟢 idle"),
        "roleless → role shows —, vendor still shown: {out:?}"
    );
    assert!(
        out[0].contains("\n   pi\n") && out[0].contains("\n   resume —"),
        "statusless roleless → bare harness line, no fabricated effort; resume placeholder: {out:?}"
    );
}

/// v0.8.23 review §3.2-5 (item 2c) — `/status` leads with a standalone
/// "你在哪" header line (project slug + current session sid/role) ahead
/// of the run-state line (`📍 🟢 idle`), so the two-pointer (project ×
/// session) mental model has one line answering both — and every fact
/// (identity / model / ctx) appears exactly once.
#[tokio::test]
async fn gateway_status_leads_with_where_am_i_header() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let out = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        out[0].starts_with("🧭 → alpha/s1\n📍 🟢 idle · turn 0\n   pi · reviewer"),
        "leads with the you-are-here header before the existing body: {out:?}"
    );
}

/// v0.8.19 `/status` — empty fleet renders a friendly line, never an error.
#[tokio::test]
async fn gateway_status_empty_is_friendly() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    let out = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert_eq!(out, vec!["no sessions — start one with /new"]);
}

/// `/status` running-task block — background workflows (`local_workflow`)
/// are counted and labeled separately from subagents; a workflow's empty
/// `subagent_type` must NOT fall back to the "subagent" label.
#[test]
fn format_running_tasks_distinguishes_workflows_from_subagents() {
    fn task(id: &str, kind: &str, desc: &str, task_type: &str) -> RunningTask {
        RunningTask {
            task_id: id.into(),
            kind: kind.into(),
            description: desc.into(),
            task_type: task_type.into(),
            started: std::time::Instant::now(),
            backgrounded: false,
        }
    }
    // Nothing running → nothing rendered.
    assert_eq!(format_running_tasks(&[]), "");
    // Subagents only → the pre-workflow header, kind from subagent_type.
    let subs = [task("a1", "code-reviewer", "review auth", "local_agent")];
    let s = format_running_tasks(&subs);
    assert!(s.contains("在跑 subagent (1):"), "{s}");
    assert!(s.contains("code-reviewer「review auth」"), "{s}");
    // Mixed → both kinds counted in the header; the workflow row is labeled
    // "workflow" even though its subagent_type is empty.
    let mixed = [
        task("a1", "", "find bugs", "local_agent"),
        task("w1", "", "audit the codebase", "local_workflow"),
    ];
    let s = format_running_tasks(&mixed);
    assert!(s.contains("在跑 subagent (1) + workflow (1):"), "{s}");
    assert!(s.contains("subagent「find bugs」"), "{s}");
    assert!(s.contains("workflow「audit the codebase」"), "{s}");
    // Workflows only (e.g. an idle session with a background run).
    let wf = [task("w1", "", "migrate call sites", "local_workflow")];
    let s = format_running_tasks(&wf);
    assert!(s.contains("在跑 workflow (1):"), "{s}");
    // Shells (`local_bash`) get their own bucket + row label; an idle
    // session with an in-flight `make test` renders it instead of a bare
    // `🟢 idle`. BACKGROUND-NESS is the vendor's own answer
    // (`background_tasks_changed`), so only what pi actually
    // backgrounded is called 后台任务 — a plain foreground `Bash` call is
    // a `local_bash` task too, and calling it a background task sent a
    // user debugging an 11-hour silence looking for a script that did not
    // exist (GitHub #206 P4).
    let backgrounded = |mut t: RunningTask| {
        t.backgrounded = true;
        t
    };
    let bg = [
        backgrounded(task("b1", "", "make test full suite", "local_bash")),
        backgrounded(task("b2", "", "watch /tmp/maketest.log", "local_bash")),
        task("a1", "code-reviewer", "review auth", "local_agent"),
    ];
    let s = format_running_tasks(&bg);
    assert!(s.contains("在跑 subagent (1) + 后台任务 (2):"), "{s}");
    assert!(s.contains("后台「make test full suite」"), "{s}");
    assert!(s.contains("后台「watch /tmp/maketest.log」"), "{s}");
    // A foreground `Bash` the vendor did NOT background is a command, and
    // says so — in the header count and on its own row.
    let fg = [task("b3", "", "cargo test --workspace", "local_bash")];
    let s = format_running_tasks(&fg);
    assert!(s.contains("在跑 命令 (1):"), "{s}");
    assert!(!s.contains("后台"), "a foreground command is not 后台: {s}");
    assert!(s.contains("命令「cargo test --workspace」"), "{s}");
    // Mixed shells count in their own buckets.
    let both = [
        backgrounded(task("b1", "", "make test", "local_bash")),
        task("b3", "", "git status", "local_bash"),
    ];
    let s = format_running_tasks(&both);
    assert!(s.contains("在跑 后台任务 (1) + 命令 (1):"), "{s}");
}

/// The outlives-turn vocabulary the working-signal check shares with the
/// harness turn-end eviction: whatever the vendor reports as BACKGROUND,
/// plus the `local_workflow` / `local_bash` fallback, survives a turn
/// boundary; a subagent that BLOCKS its turn is turn-scoped.
///
/// The `backgrounded` leg is what keeps `/status` honest about an async
/// `Agent` launch (same `local_agent` task_type as a blocking one, but it
/// keeps running for hours after its launching turn ends), while a
/// blocking subagent still counts as proof THIS turn is alive so a main
/// session waiting on one never mis-reads STUCK.
#[test]
fn outlives_turn_vocabulary_covers_workflows_bg_shells_and_backgrounded() {
    fn t(task_type: &str, backgrounded: bool) -> RunningTask {
        RunningTask {
            task_id: "x".into(),
            kind: String::new(),
            description: String::new(),
            task_type: task_type.into(),
            started: std::time::Instant::now(),
            backgrounded,
        }
    }
    assert!(t("local_workflow", false).outlives_turn());
    assert!(t("local_bash", false).outlives_turn());
    assert!(
        !t("local_agent", false).outlives_turn(),
        "blocking subagent"
    );
    assert!(t("local_agent", true).outlives_turn(), "async Agent launch");
    assert!(!t("", false).outlives_turn());
}

/// v0.8.19 `/status` — ACL: a foreign IM chat does NOT see another chat's
/// sessions (mirrors `/sessions` own-only). The owner sees its own.
#[tokio::test]
async fn gateway_status_acl_is_own_only() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    // tg-1 owns s1.
    gateway
        .handle_text("telegram", "tg-1", "rob", "/new pi reviewer")
        .await
        .unwrap();
    // A DIFFERENT telegram chat sees nothing (own-only isolation).
    let foreign = gateway
        .handle_text("telegram", "tg-2", "bob", "/status")
        .await
        .unwrap();
    assert_eq!(foreign, vec!["no sessions — start one with /new"]);
    // The web console (shared pool) DOES NOT see an IM-created session.
    let web = gateway
        .handle_text("web", "web-chat", "web-user", "/status")
        .await
        .unwrap();
    assert_eq!(web, vec!["no sessions — start one with /new"]);
    // The owner sees its own session.
    let owner = gateway
        .handle_text("telegram", "tg-1", "rob", "/status")
        .await
        .unwrap();
    assert_eq!(owner.len(), 1);
    assert!(owner[0].contains("📍 🟢 idle"), "got: {owner:?}");
}

/// v0.8.19 `/status` — when the session's handle carries a stream-json
/// `vendor_uuid` (the real Anthropic `--resume` id), `/status` surfaces it
/// verbatim next to the sid as `resume <uuid>` (not the `resume —`
/// fallback). Mirrors how the live daemon's persisted handle holds the id
/// across restarts.
#[tokio::test]
async fn gateway_status_shows_real_vendor_resume_uuid() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    // Inject a vendor_uuid into the handle the way a stream-json spawn would
    // (the FakeAdapter returns an empty `raw_extras`).
    let uuid = "43e8b6b9-f233-4612-91e5-fc94e935c448";
    {
        let s = gateway.sessions.get_mut("s1").expect("session s1");
        s.thread.raw_extras = serde_json::json!({ "vendor_uuid": uuid });
    }
    let out = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    assert!(
        out[0].contains(&format!("resume {uuid}")),
        "the real --resume uuid must show in the deep view: {out:?}"
    );
    assert!(out[0].contains("📍 🟢 idle"), "got: {out:?}");
}

/// v0.8.19 `/status` — registered in the command set + dispatches via
/// `handle_text` (it routes as a gateway command, never as turn text).
#[tokio::test]
async fn gateway_status_is_registered_and_dispatches() {
    assert!(
        GATEWAY_COMMANDS.iter().any(|c| c.name == "/status"),
        "/status must be registered in GATEWAY_COMMANDS"
    );
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    let out = gateway
        .handle_text("mock", "chat-1", "alice", "/status")
        .await
        .unwrap();
    // Dispatched as a command (the friendly empty-fleet reply), and the fake
    // adapter never received a turn submission.
    assert_eq!(out, vec!["no sessions — start one with /new"]);
    assert!(
        fake.submissions.lock().await.is_empty(),
        "/status must not submit a turn"
    );
}

/// v0.8.19 `/status` — the duration humanizer used on the working / stuck
/// lines: compact `45s` / `1m12s` / `6m` / `2h3m`, seconds dropped at ≥ 1h.
#[test]
fn humanize_dur_is_compact() {
    use std::time::Duration;
    assert_eq!(humanize_dur(Duration::from_secs(0)), "0s");
    assert_eq!(humanize_dur(Duration::from_secs(45)), "45s");
    assert_eq!(humanize_dur(Duration::from_secs(72)), "1m12s");
    assert_eq!(humanize_dur(Duration::from_secs(360)), "6m");
    assert_eq!(humanize_dur(Duration::from_secs(7380)), "2h3m");
    assert_eq!(humanize_dur(Duration::from_secs(7200)), "2h");
    // Sub-second rounds down to 0s (never panics / never blank).
    assert_eq!(humanize_dur(Duration::from_millis(400)), "0s");
}

/// v0.8.18 柱2 (multi-user soft-partition 档0) — own-only isolation: a
/// session created by one chat is NOT visible OR addressable from a
/// DIFFERENT chat, even in the same project. This REVERSES the v0.8.13
/// cross-frontend-by-project sharing so two IM chats (distinct `chat_id`s)
/// on one machine never cross. The OWNER keeps full visibility + addressing.
/// (Same-user web↔IM cross-frontend reach returns via 档1.) — the async
/// integration check for this is `gateway_sessions_are_own_only_across_chats`
/// below; the test directly here is the pure unit check of the same rule.
///
/// v0.8.20 web↔IM convergence — a per-tenant IM bot (`telegram@<tid>`) and
/// that tenant's web console are ONE identity (`user:<tid>`): the bot sees the
/// tenant's WEB-created sessions (and the tenant's web sees the bot's). It
/// still sees NOTHING of other tenants or the admin pool. The admin/global
/// bot keeps the operator "own + all web" view.
#[test]
fn session_owner_visibility_converges_tenant_web_and_im() {
    let (gw, _proj) = acl_gateway();
    // A web-created session's OWNER is the canonical user identity
    // (`user:<id>`), derived by `canonical_owner` from the web frontend chat.
    let web_a = canonical_owner(&ChatKey::new("web", "uaaa", "uaaa")).identity(); // user:uaaa
    let web_b = canonical_owner(&ChatKey::new("web", "ubbb", "ubbb")).identity(); // user:ubbb
    let web_admin = canonical_owner(&ChatKey::new("web", "web-api", "web-api")).identity();
    let admin_tg = ChatKey::new("telegram", "339", "rob");
    let bot_a = ChatKey::new("telegram@uaaa", "111", "alice"); // uaaa's IM bot
    let bot_b = ChatKey::new("telegram@ubbb", "222", "bob");

    // CONVERGENCE: uaaa's bot canonicalizes to user:uaaa → it sees uaaa's
    // web-created sessions (owner user:uaaa).
    assert!(
        gw.owner_identity_visible(&bot_a, &web_a),
        "a tenant bot sees its tenant's web-created sessions (convergence)"
    );
    // ISOLATION: not the admin pool, not another tenant, not the admin IM.
    assert!(
        !gw.owner_identity_visible(&bot_a, &web_admin),
        "no admin pool"
    );
    assert!(
        !gw.owner_identity_visible(&bot_a, &web_b),
        "no other tenant"
    );
    assert!(
        !gw.owner_identity_visible(&bot_a, &admin_tg.identity()),
        "no admin IM"
    );
    assert!(
        !gw.owner_identity_visible(&bot_b, &web_a),
        "ubbb's bot doesn't see uaaa's sessions"
    );

    // The admin/global bot: own + its OWN web console pool — NOT a
    // tenant's. (the 2026-07-28 cross-user fix: the old blanket `user:*` pool
    // pushed tenants' sessions into the owner's IM bot, where a `/use` on a
    // listed sid then re-pointed that session's `reply_to` at the admin
    // chat — "IM receives another user's session messages".)
    assert!(gw.owner_identity_visible(&admin_tg, &admin_tg.identity()));
    assert!(gw.owner_identity_visible(&admin_tg, &web_admin));
    assert!(
        !gw.owner_identity_visible(&admin_tg, &web_a),
        "the admin/global bot must NOT see a tenant's web sessions"
    );
    // ... and symmetrically, a tenant's WEB console (channel "web", not a
    // bot channel) sees neither the admin pool nor another tenant.
    let web_console_a = ChatKey::new("web", "uaaa", "uaaa");
    assert!(gw.owner_identity_visible(&web_console_a, &web_a));
    assert!(!gw.owner_identity_visible(&web_console_a, &web_b));
    assert!(!gw.owner_identity_visible(&web_console_a, &web_admin));
    assert!(!gw.owner_identity_visible(&web_console_a, &admin_tg.identity()));
}

/// PRIVILEGE IS A NAME (2026-07-28 owner report, part 2). Reaching a bot
/// must not make you the operator — the transport allowlist used to double
/// as the privilege grant, so a bot open to the world (`allowed_user_ids:
/// ["*"]`, which is what the reporter's chat bot carried) served EVERY
/// stranger as the box owner: all projects, all sessions, spawn anywhere.
#[test]
fn wildcard_allowlist_names_nobody_so_grants_nobody() {
    let owner = ChatKey::new("lark", "oc_room", "ou_owner");
    let stranger = ChatKey::new("lark", "oc_other", "ou_stranger");

    // `"*"` — an explicit "anyone may talk" — names nobody.
    let (mut gw, _proj) = acl_gateway();
    assert_eq!(
        gw.bind_operator_allowlist("lark", ["*".to_string()]),
        OperatorBindingKind::Wildcard
    );
    assert_eq!(
        gw.principal(&owner),
        Principal::Guest("lark:oc_room".into())
    );
    assert_eq!(
        gw.principal(&stranger),
        Principal::Guest("lark:oc_other".into())
    );
    // A guest sees no project — not the owner's, not a legacy unowned one.
    assert!(!gw.chat_can_see_project_owner(&stranger, None));
    assert!(!gw.chat_can_see_project_owner(&stranger, Some("user:web-api")));
    assert!(!gw.chat_can_see_project_owner(&stranger, Some("user:ualice")));

    // Naming the owner takes the bot back: chat authorizes by SENDER
    // open_id, Telegram by chat id — either field may carry the name.
    let (mut named, _proj) = acl_gateway();
    assert_eq!(
        named.bind_operator_allowlist("lark", ["ou_owner".to_string()]),
        OperatorBindingKind::Named
    );
    assert_eq!(named.principal(&owner), Principal::Operator);
    assert_eq!(
        named.principal(&stranger),
        Principal::Guest("lark:oc_other".into())
    );
    assert!(named.chat_can_see_project_owner(&owner, Some("user:web-api")));

    // An UNCONFIGURED platform keeps the legacy single-operator assumption
    // (a half-configured owner must not be locked out of their own bot);
    // the daemon warns about it at startup instead.
    let (plain, _proj) = acl_gateway();
    assert_eq!(plain.principal(&owner), Principal::Operator);
}

/// A principal never inherits the box's DEFAULT project. This was the
/// widest hole in the IM path: a tenant's bot (or any unnamed chat) that
/// had never `/cd`'d anywhere silently resolved to the owner's default
/// project, and the implicit first-message spawn then started an agent
/// inside the owner's working tree.
#[tokio::test]
async fn spawn_never_falls_back_to_a_project_the_caller_cannot_see() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join(".patele"),
        projects_root: tmp.path().join("projects"),
    };
    std::fs::create_dir_all(&paths.root).unwrap();
    seed_owned_project(&paths, "ops", Some("user:web-api"));
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "ops", paths.projects_root.join("ops"));
    gateway.enable_project_creation(paths.clone());
    gateway.bind_operator_allowlist("telegram", ["339".to_string()]);

    // A tenant's own bot: owns nothing yet → refused, with the next step.
    let err = gateway
        .handle_text("telegram@ualice", "111", "alice", "hello")
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("/newproject"), "actionable refusal: {msg}");
    assert!(
        !msg.contains("ops"),
        "must not name the owner's project: {msg}"
    );

    // An unnamed chat on the owner's bot is a guest — same refusal, pointed
    // at the binding step instead.
    let guest = gateway
        .handle_text("telegram", "999", "eve", "hello")
        .await
        .unwrap_err();
    assert!(
        format!("{guest:#}").contains("绑定"),
        "guest is told to get bound: {guest:#}"
    );

    // Nothing was created in the owner's project.
    assert!(gateway.session_views().is_empty(), "no session may exist");

    // The owner's own named chat still spawns there.
    gateway
        .handle_text("telegram", "339", "rob", "/new pi reviewer")
        .await
        .unwrap();
    assert_eq!(
        gateway
            .session_views()
            .iter()
            .map(|v| v.project.as_str())
            .collect::<Vec<_>>(),
        vec!["ops"]
    );
}

/// v0.8.21 cold-resume ACL — `owner_identity_visible` reads a persisted
/// `meta.owner` when resuming a STOPPED session, and must agree with the
/// live gate (`chat_can_access`). The regression it guards: the
/// earlier cold path reconstructed a `ChatKey` via `from_identity` and
/// compared with `==`, but `ChatKey` equality includes `user_id` while
/// `identity()` drops it — so an admin IM bot (whose `canonical_owner` keeps
/// the sender's `user_id`) was wrongly DENIED resume of its OWN session.
#[test]
fn owner_identity_visible_matches_live_acl_on_strings() {
    let (gw, _proj) = acl_gateway();
    // meta.owner is the canonical identity STRING (user_id dropped).
    let admin_tg = ChatKey::new("telegram", "339", "rob"); // user_id ≠ chat_id
    let admin_owns = canonical_owner(&admin_tg).identity(); // "telegram:339"

    // THE REGRESSION: the admin bot must see its own cold session even
    // though `meta.owner` ("telegram:339") lost the "rob" user_id.
    assert!(
        gw.owner_identity_visible(&admin_tg, &admin_owns),
        "owner must see its own stopped session (user_id round-trip must not deny)"
    );
    // A DIFFERENT admin chat (other chat_id) does not see it.
    let other_tg = ChatKey::new("telegram", "999", "eve");
    assert!(!gw.owner_identity_visible(&other_tg, &admin_owns));

    // Web/tenant convergence + isolation, mirrored from the live-ACL test.
    let web_a = canonical_owner(&ChatKey::new("web", "uaaa", "uaaa")).identity(); // user:uaaa
    let bot_a = ChatKey::new("telegram@uaaa", "111", "alice");
    let bot_b = ChatKey::new("telegram@ubbb", "222", "bob");
    assert!(
        gw.owner_identity_visible(&bot_a, &web_a),
        "a tenant bot sees its tenant's web-created (cold) sessions"
    );
    assert!(
        !gw.owner_identity_visible(&bot_b, &web_a),
        "another tenant's bot does NOT"
    );
    assert!(
        !gw.owner_identity_visible(&bot_a, &admin_owns),
        "a tenant bot gets no admin pool"
    );
    // The admin/global bot sees its OWN web pool — never a tenant's (the
    // cold-resume twin of the 2026-07-28 cross-user fix).
    assert!(gw.owner_identity_visible(
        &admin_tg,
        &canonical_owner(&ChatKey::new("web", "web-api", "web-api")).identity()
    ));
    assert!(
        !gw.owner_identity_visible(&admin_tg, &web_a),
        "the admin/global bot must NOT cold-resume a tenant's session"
    );
}

/// IM PROJECT ACL — the multi-user isolation the leaky unfiltered project
/// list broke: a tenant must NOT see the admin's projects (the reported
/// bug), and the operator must never peek into a tenant's — SYMMETRIC with
/// the web REST list (`build_projects` → `Identity::can_see_owner`) and the
/// MCP list (`visible_user_projects`), since all three now authorize off the
/// same `ProjectState.owner` through the same core policy
/// (`patele_core::identity::can_see_owner`). Pure-predicate twin of
/// `session_owner_visibility_converges_tenant_web_and_im` (the session
/// rule), keyed on PROJECT owners instead of session owners.
#[test]
fn project_acl_isolates_tenants_from_admin_and_each_other() {
    let (gw, _proj) = acl_gateway();
    // Project owner tags, as `/newproject` + web `POST /projects` stamp
    // them: a tenant's project is `user:<id>`, the admin's is the shared web
    // pool `user:web-api` or its own IM `telegram:<chat_id>`, a legacy
    // `patele init` project is unowned (`None`).
    let admin_web = Some("user:web-api");
    let admin_im = Some("telegram:339");
    let tenant_a = Some("user:ualice");
    let tenant_b = Some("user:ubob");
    let unowned: Option<&str> = None;

    // A per-tenant IM bot (`telegram@ualice`) — the "user" in the bug report
    // — and its own web console (channel "web", tenant id as chat_id) are ONE
    // identity, so BOTH frontends see exactly the same projects (web/IM
    // symmetry): ONLY the tenant's own, never the admin's (web OR IM), never
    // another tenant's, never a legacy unowned one.
    for viewer in [
        ChatKey::new("telegram@ualice", "111", "alice"),
        ChatKey::new("web", "ualice", "ualice"),
    ] {
        assert!(
            gw.chat_can_see_project_owner(&viewer, tenant_a),
            "a tenant sees its own project ({})",
            viewer.channel
        );
        assert!(
            !gw.chat_can_see_project_owner(&viewer, admin_web),
            "a tenant must NOT see the admin's web project ({})",
            viewer.channel
        );
        assert!(
            !gw.chat_can_see_project_owner(&viewer, admin_im),
            "a tenant must NOT see the admin's IM project ({})",
            viewer.channel
        );
        assert!(
            !gw.chat_can_see_project_owner(&viewer, tenant_b),
            "a tenant must NOT see another tenant's project ({})",
            viewer.channel
        );
        assert!(
            !gw.chat_can_see_project_owner(&viewer, unowned),
            "a tenant must NOT see a legacy unowned project ({})",
            viewer.channel
        );
    }

    // The operator (owner's global IM bot ≡ admin web console) sees every
    // NON-tenant project — its own web pool, its own IM projects, and legacy
    // unowned — but NEVER a per-user tenant's private project (exactly what
    // web admin sees via `can_see_owner`).
    for op in [
        ChatKey::new("telegram", "339", "rob"),
        ChatKey::new("web", "web-api", "web-api"),
    ] {
        assert!(
            gw.chat_can_see_project_owner(&op, admin_web),
            "operator sees its own web pool ({})",
            op.channel
        );
        assert!(
            gw.chat_can_see_project_owner(&op, admin_im),
            "operator sees its own IM project ({})",
            op.channel
        );
        assert!(
            gw.chat_can_see_project_owner(&op, unowned),
            "operator sees legacy unowned projects ({})",
            op.channel
        );
        assert!(
            !gw.chat_can_see_project_owner(&op, tenant_a),
            "operator must NOT peek into a tenant's project ({})",
            op.channel
        );
    }
}

/// IM `/projects` + `/cd` end-to-end — proves the owner ACL is WIRED at the
/// command surface, not just correct as a predicate: a tenant's `/projects`
/// lists only its OWN project, and it cannot `/cd` into — then spawn sessions
/// in — the admin's project by typing the slug. Seeds real owned
/// `state.json`s read through `collect_projects` (the SAME source the web
/// list reads), so a future refactor that keeps `chat_can_see_project_owner`
/// but stops `visible_project_slugs` / `change_project` from calling it would
/// still fail here — the gap the pure-predicate test above can't catch.
#[tokio::test]
async fn im_project_list_and_cd_hide_other_owners_projects() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join(".patele"),
        projects_root: tmp.path().join("projects"),
    };
    std::fs::create_dir_all(&paths.root).unwrap();
    seed_owned_project(&paths, "tenant-proj", Some("user:ualice"));
    seed_owned_project(&paths, "admin-proj", Some("user:web-api"));
    seed_owned_project(&paths, "cli-proj", None); // legacy, unowned

    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake, "seed", tmp.path().join("seed"));
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("telegram", ["339".to_string()]);
    gateway.enable_project_creation(paths);

    let tenant = ChatKey::new("telegram@ualice", "111", "alice");
    let admin = ChatKey::new("telegram", "339", "rob");

    // THE BUG: the tenant's `/projects` lists ONLY its own project.
    assert_eq!(
        gateway.visible_project_slugs(&tenant),
        vec!["tenant-proj".to_string()],
        "a tenant's /projects must not include the admin's or legacy projects"
    );
    // The operator sees the admin + legacy projects, not the tenant's private.
    let admin_visible = gateway.visible_project_slugs(&admin);
    assert!(
        admin_visible.contains(&"admin-proj".to_string())
            && admin_visible.contains(&"cli-proj".to_string()),
        "operator sees its own + legacy, got {admin_visible:?}"
    );
    assert!(
        !admin_visible.contains(&"tenant-proj".to_string()),
        "operator must not peek into a tenant's project, got {admin_visible:?}"
    );

    // Addressing is gated too: the tenant can't `/cd` into the admin's
    // project by typing the slug — it reads identically to a nonexistent one
    // ("unknown project"), leaking no existence — but CAN `/cd` into its own.
    let err = gateway
        .change_project(&tenant, "admin-proj")
        .expect_err("tenant must not /cd into the admin's project");
    assert!(
        err.to_string().contains("unknown project"),
        "expected an unknown-project error, got {err}"
    );
    assert!(
        gateway.change_project(&tenant, "tenant-proj").is_ok(),
        "a tenant must be able to /cd into its OWN project"
    );
}

/// v0.8.21 cold-resume ACL (web path) — `resume_stopped_session` resolves a
/// sid across ALL registered projects (`find_meta_for_sid`), so the web
/// caller's authorised slug MUST bind the resolved project. Without the
/// `expected_slug` guard a tenant authorised for project B could resume a
/// session belonging to project A by POSTing A's sid under B's slug. This
/// proves a mismatched slug is rejected BEFORE any child is spawned.
#[tokio::test]
async fn resume_stopped_session_rejects_cross_project_slug_before_spawn() {
    let alpha_dir = tempfile::TempDir::new().unwrap();
    let beta_dir = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha_dir.path());
    gateway.register_project("beta", beta_dir.path());

    // A stopped session s1 belongs to project alpha (meta.json on disk).
    let meta = SessionMeta {
        model_pinned_generation: None,
        mode: None,
        managed_by: Default::default(),
        stopped_at: None,
        sid: "s1".into(),
        slug: "alpha".into(),
        vendor: AgentVendor::Pi,
        protocol: SessionProtocol::StreamJson,
        role: String::new(),
        permission_mode: PermissionMode::Skip,
        owner: "user:web-api".into(),
        vendor_uuid: String::new(),
        model: None,
        observed_model: None,
        effort: None,
        host: "local".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        last_active: "2026-01-01T00:00:00Z".into(),
        origin: SessionOrigin::Patele,
        title: None,
        title_source: None,
        title_updated_at: None,
        tool_face: None,
        turn_count: 0,
        cost_usd: None,
        tokens_total: None,
        role_sha: None,
        trigger: None,
        parent_sid: None,
        spawned_by_role: None,
        delegation_depth: 0,
    };
    write_session_meta(alpha_dir.path(), &meta).unwrap();

    // Resuming s1 under the WRONG slug (beta) must be rejected, and crucially
    // must NOT spawn the child.
    let denied = gateway
        .resume_stopped_session("s1", "user:web-api", Some("beta"))
        .await;
    assert!(
        denied.is_err(),
        "resume must reject a sid that doesn't belong to the authorised slug"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        0,
        "a rejected cross-project resume must not spawn a child"
    );

    // The correct slug (alpha) proceeds to spawn (the guard doesn't over-block).
    let allowed = gateway
        .resume_stopped_session("s1", "user:web-api", Some("alpha"))
        .await;
    assert!(
        allowed.is_ok(),
        "the owning project's slug is allowed: {allowed:?}"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        1,
        "correct slug spawns once"
    );
}

/// Web send-resume-by-sid — the two helpers the web turn handler leans on to
/// cold-resume a session that "disappeared" (evicted for capacity, dropped
/// by a daemon restart whose rebuild failed, or stopped) instead of 404-ing:
/// `is_session_live` tracks live-map membership, and `project_slug_for_sid`
/// resolves the owning project of a STOPPED session from its on-disk
/// `meta.json` (uncapped — unlike the web rail's history list) so `gate_sid`
/// admits the caller and the turn can resume it.
#[tokio::test]
async fn stopped_session_still_resolves_its_project_for_send_resume() {
    let alpha_dir = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha_dir.path());

    // A stopped session s1 (meta.json on disk, never spawned → not live).
    let meta = SessionMeta {
        model_pinned_generation: None,
        mode: None,
        managed_by: Default::default(),
        stopped_at: None,
        sid: "s1".into(),
        slug: "alpha".into(),
        vendor: AgentVendor::Pi,
        protocol: SessionProtocol::StreamJson,
        role: String::new(),
        permission_mode: PermissionMode::Skip,
        owner: "user:web-api".into(),
        vendor_uuid: String::new(),
        model: None,
        observed_model: None,
        effort: None,
        host: "local".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        last_active: "2026-01-01T00:00:00Z".into(),
        origin: SessionOrigin::Patele,
        title: None,
        title_source: None,
        title_updated_at: None,
        tool_face: None,
        turn_count: 0,
        cost_usd: None,
        tokens_total: None,
        role_sha: None,
        trigger: None,
        parent_sid: None,
        spawned_by_role: None,
        delegation_depth: 0,
    };
    write_session_meta(alpha_dir.path(), &meta).unwrap();

    // Not in the live map...
    assert!(
        !gateway.is_session_live("s1"),
        "a stopped session is not live"
    );
    // ...but the turn handler can still resolve its project from meta.json
    // (the fix: resolve → cold-resume rather than 404 the "vanished" sid).
    assert_eq!(
        gateway.project_slug_for_sid("s1").as_deref(),
        Some("alpha"),
        "a stopped session still resolves its owning project from meta.json"
    );
    // A genuinely unknown sid resolves to nothing → a real 404.
    assert!(
        gateway.project_slug_for_sid("s999").is_none(),
        "an unknown sid resolves to no project"
    );

    // Resuming it (what the web turn now does before submitting) re-admits
    // it into the live map, so the subsequent submit finds a live session.
    gateway
        .resume_stopped_session("s1", "user:web-api", Some("alpha"))
        .await
        .unwrap();
    assert!(
        gateway.is_session_live("s1"),
        "resume re-admits s1 into the live map, so the turn can proceed"
    );
    assert_eq!(
        gateway.project_slug_for_sid("s1").as_deref(),
        Some("alpha"),
        "a live session resolves its project from the live map"
    );
}

/// v0.8.21 IM cold-resume — `/use <sid>` on a STOPPED session (meta.json on
/// disk, no live thread) re-activates it, and the own-only ACL still holds:
/// a chat that doesn't own it reads it as unknown (no existence leak) and
/// the denied `/use` must NOT resurrect it; the owner resumes it. The IM
/// peer of the web `POST .../resume` path.
#[tokio::test]
async fn im_use_cold_resumes_stopped_session_own_only() {
    let proj = tempfile::TempDir::new().unwrap();
    let agents = proj.path().join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("reviewer.md"),
        "---\nname: reviewer\n---\nbody\n",
    )
    .unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    // Owner creates s1, then stops it: the live thread is gone but meta.json
    // survives, so it shows up in history.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    assert!(
        gateway.session_views().iter().any(|v| v.sid == "s1"),
        "created s1"
    );
    gateway.stop_session_detached("s1").await.unwrap();
    assert!(
        !gateway.session_views().iter().any(|v| v.sid == "s1"),
        "s1 is stopped (no longer live)"
    );
    assert!(
        gateway
            .list_history_sessions("alpha")
            .iter()
            .any(|m| m.sid == "s1"),
        "stopped s1 survives in history (meta.json kept)"
    );

    // A different chat cannot cold-resume it — own-only ACL reads it as
    // unknown (no existence leak), and the denied /use must not resurrect it.
    let denied = gateway
        .handle_text("mock", "chat-2", "bob", "/use s1")
        .await
        .unwrap();
    assert_eq!(
        denied,
        vec!["unknown session for this chat: s1\n↓ 查看状态 → /status".to_string()]
    );
    assert!(
        !gateway.session_views().iter().any(|v| v.sid == "s1"),
        "a denied /use must not resurrect the session"
    );

    // The owner /use s1 cold-resumes it from meta.json → live again.
    let resumed = gateway
        .handle_text("mock", "chat-1", "alice", "/use s1")
        .await
        .unwrap();
    assert_eq!(
        resumed,
        vec!["resumed session s1\n↓ 查看状态 → /status".to_string()]
    );
    assert!(
        gateway.session_views().iter().any(|v| v.sid == "s1"),
        "owner cold-resumed s1 from meta.json"
    );
}

/// Send-resume symmetry (the architectural twin of the web-turn fix) — the
/// shared `submit_to_sid` core (which the web turn, MCP `agent`
/// and the `@handle` mirror all funnel through) COLD-RESUMES a session that
/// left the live map, instead of erroring "current session missing". This is
/// the deepest resume-by-sid rung now living in the submit core alongside the
/// in-map dead-child revive — so every frontend revives a "disappeared"
/// session identically, not just the web handler.
#[tokio::test]
async fn submit_to_sid_cold_resumes_a_stopped_session() {
    let proj = tempfile::TempDir::new().unwrap();
    let agents = proj.path().join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("reviewer.md"),
        "---\nname: reviewer\n---\nbody\n",
    )
    .unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    // Create s1, then stop it — live thread gone, meta.json kept.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    assert!(gateway.is_session_live("s1"), "created s1");
    gateway.stop_session_detached("s1").await.unwrap();
    assert!(
        !gateway.is_session_live("s1"),
        "s1 stopped (left the live map)"
    );
    let starts_before = fake.starts.load(Ordering::SeqCst);

    // A turn addressed by sid must revive it (not "current session missing").
    let turn = gateway.submit_to_sid("s1", "back to work".into()).await;
    assert!(
        turn.is_ok(),
        "submit_to_sid must cold-resume a stopped session: {turn:?}"
    );
    assert!(gateway.is_session_live("s1"), "the send revived s1");
    assert!(
        fake.starts.load(Ordering::SeqCst) > starts_before,
        "cold-resume re-spawned the child"
    );

    // A genuinely unknown sid still errors (no meta → nothing to resume).
    assert!(
        gateway.submit_to_sid("s404", "x".into()).await.is_err(),
        "an unknown sid has no meta to resume from"
    );
}

/// v0.8.23 review §3.2-5 (item 2b) — `/use @<role>` resolves to the ONE
/// chat-visible session carrying that role (unambiguous case).
#[tokio::test]
async fn use_at_role_shorthand_resolves_unambiguous_role() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap(); // s1
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi qa")
        .await
        .unwrap(); // s2, now current
    let used = gateway
        .handle_text("mock", "chat-1", "alice", "/use @reviewer")
        .await
        .unwrap();
    assert_eq!(
        used,
        vec!["using session s1\n↓ 查看状态 → /status".to_string()]
    );
}

/// v0.8.23 review §3.2-5 (item 2b) — two sessions share a role: `/use
/// @role` resolves the ambiguity SILENTLY by recency (most-recent
/// `last_active` wins; sid-desc tiebreaks when `last_active` is
/// unavailable, as here with no real project backing meta.json) rather
/// than erroring.
#[tokio::test]
async fn use_at_role_shorthand_ambiguous_picks_most_recent() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap(); // s1
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap(); // s2 — same role, spawned later
    let used = gateway
        .handle_text("mock", "chat-1", "alice", "/use @reviewer")
        .await
        .unwrap();
    assert_eq!(
        used,
        vec!["using session s2\n↓ 查看状态 → /status".to_string()],
        "ambiguous role resolves to the most-recently-active session"
    );
}

/// v0.8.23 review §3.2-5 (item 2b) — an unmatched role is a clear usage
/// error listing the roles this chat CAN see, not a silent no-op.
#[tokio::test]
async fn use_at_role_shorthand_unknown_role_lists_available_roles() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let err = gateway
        .handle_text("mock", "chat-1", "alice", "/use @qa")
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("qa"), "names the unmatched role: {msg}");
    assert!(msg.contains("reviewer"), "lists the available roles: {msg}");
}

/// v0.8.23 review §3.2-5 (item 2b) — `@role` visibility follows the SAME
/// own-only ACL as `/sessions`/`/status` (`chat_can_access`): a foreign
/// chat's session with a matching role must not resolve, and must not
/// leak into the "available roles" list either.
#[tokio::test]
async fn use_at_role_shorthand_respects_chat_acl() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    // tg-1 owns a `reviewer` session.
    gateway
        .handle_text("telegram", "tg-1", "rob", "/new pi reviewer")
        .await
        .unwrap();
    // A different IM chat cannot see it via @role — own-only isolation.
    let err = gateway
        .handle_text("telegram", "tg-2", "bob", "/use @reviewer")
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        !msg.contains("reviewer"),
        "another chat's role must not leak into the available-roles hint: {msg}"
    );
}

#[tokio::test]
async fn gateway_sessions_are_own_only_across_chats() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    // v0.8.22 P0-3/P0-4 — isolated tempdir (see
    // `gateway_sessions_shows_model_and_context` for why the shared
    // "/tmp/alpha" literal is unsafe now that `/sessions` also reads
    // on-disk history).
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    // chat-1 creates a session in the default project "alpha".
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    // chat-2 (a different chat/user) in the SAME default project "alpha"
    // does NOT see chat-1's session (own-only; pre-0.8.18 the same-project
    // leak would have shown it).
    let seen = gateway
        .handle_text("mock", "chat-2", "bob", "/sessions")
        .await
        .unwrap();
    assert_eq!(seen, vec!["📁 当前项目: alpha\n暂无会话 —— /new 开一个"]);

    // …and cannot ADDRESS it: /use is refused for a non-owner and reads as
    // unknown (no existence leak).
    let used = gateway
        .handle_text("mock", "chat-2", "bob", "/use s1")
        .await
        .unwrap();
    assert_eq!(
        used,
        vec!["unknown session for this chat: s1\n↓ 查看状态 → /status"]
    );

    // The OWNER still sees + uses its own session.
    let owner_sees = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(owner_sees, vec!["📁 当前项目: alpha\ns1 pi"]);
    let owner_uses = gateway
        .handle_text("mock", "chat-1", "alice", "/use s1")
        .await
        .unwrap();
    assert_eq!(owner_uses, vec!["using session s1\n↓ 查看状态 → /status"]);
}

/// v0.8.18 柱2 档0 (regression fix) — the web console is a SHARED operator
/// pool: a session created from the web console (`owner.channel == "user"`)
/// is visible AND addressable from an IM chat. This is the common
/// single-user flow (create it on web, drive it from your phone) and the
/// exact case the first cut of own-only broke. IM-created sessions instead
/// stay private to their chat (see `gateway_sessions_are_own_only_across_chats`).
#[tokio::test]
async fn gateway_web_owned_session_visible_from_im() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    // v0.8.22 P0-3/P0-4 — isolated tempdir (see
    // `gateway_sessions_shows_model_and_context` for why the shared
    // "/tmp/alpha" literal is unsafe now that `/sessions` also reads
    // on-disk history).
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("telegram", ["339498819".to_string()]);
    let mut events = gateway.subscribe_events();
    // A session created from the web console (channel "web").
    gateway
        .handle_text("web", "web-api", "web-api", "/new pi reviewer")
        .await
        .unwrap();

    // A telegram chat SEES it (shared user pool) and can /use it. On
    // Telegram the list rides the event sink (text + switch buttons).
    let seen = list_text(
        &mut gateway,
        &mut events,
        "telegram",
        "339498819",
        "rob",
        "/sessions",
    )
    .await;
    assert_eq!(seen, vec!["📁 当前项目: alpha\ns1 pi"]);
    let used = gateway
        .handle_text("telegram", "339498819", "rob", "/use s1")
        .await
        .unwrap();
    assert_eq!(used, vec!["using session s1\n↓ 查看状态 → /status"]);
}

/// v0.8.20 web↔IM convergence — a tenant's web console and their OWN IM bot
/// (`telegram@<tid>`) are ONE identity (`user:<tid>`): the bot sees the
/// tenant's web-created sessions AND its own; a DIFFERENT tenant's bot sees
/// neither. (The admin/global bot keeps the shared-pool operator view, tested
/// in `gateway_web_owned_session_visible_from_im`.)
#[tokio::test]
async fn gateway_web_and_tenant_bot_converge() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join(".patele"),
        projects_root: tmp.path().join("projects"),
    };
    std::fs::create_dir_all(&paths.root).unwrap();
    // `alpha` belongs to tenant uaaa: a tenant reaches only what it owns, so
    // the fixture has to grant it a project rather than let it inherit the
    // daemon default (the cross-user hole `current_project_for` closed).
    seed_owned_project(&paths, "alpha", Some("user:uaaa"));
    let mut gateway = Gateway::new(fake.clone(), "alpha", paths.projects_root.join("alpha"));
    gateway.enable_project_creation(paths.clone());
    let mut events = gateway.subscribe_events();

    // Tenant uaaa creates a session on the WEB → owned user:uaaa.
    gateway
        .handle_text("web", "uaaa", "uaaa", "/new pi reviewer")
        .await
        .unwrap();
    // uaaa's OWN IM bot SEES it (convergence — the forward direction). On
    // Telegram the list rides the event sink (text + switch buttons).
    let seen = list_text(
        &mut gateway,
        &mut events,
        "telegram@uaaa",
        "111",
        "alice",
        "/sessions",
    )
    .await;
    assert!(
        seen.iter().any(|m| m.contains("s1")),
        "uaaa's bot sees its tenant's web session: {seen:?}"
    );

    // uaaa's bot creates a SECOND session → also user:uaaa.
    gateway
        .handle_text("telegram@uaaa", "111", "alice", "/new pi api")
        .await
        .unwrap();
    let both = list_text(
        &mut gateway,
        &mut events,
        "telegram@uaaa",
        "111",
        "alice",
        "/sessions",
    )
    .await;
    assert!(
        both.iter().any(|m| m.contains("s1")) && both.iter().any(|m| m.contains("s2")),
        "uaaa's bot sees BOTH its web + its own sessions: {both:?}"
    );

    // A DIFFERENT tenant's bot sees NEITHER (isolation holds).
    let other = list_text(
        &mut gateway,
        &mut events,
        "telegram@ubbb",
        "222",
        "bob",
        "/sessions",
    )
    .await;
    // Isolated down to the BANNER: ubbb owns nothing, so it reads
    // "(无项目)" instead of borrowing uaaa's slug — the project name of
    // another tenant used to leak here through the default-project fallback.
    assert_eq!(
        other,
        vec!["📁 当前项目: (无项目)\n暂无会话 —— /new 开一个"],
        "ubbb's bot is isolated from uaaa"
    );
}

/// CROSS-USER REGRESSION (2026-07-28 owner report: "IM receives other
/// users' session messages") — a TENANT's web-created session must not surface in
/// the admin/global IM bot. The old pool rule was a blanket "any `user:*`
/// owner is shared", written when the web console had one (admin) identity;
/// per-user web tokens then made every tenant's session visible there, and
/// `/use` on a listed sid re-points that session's `reply_to` at the admin
/// chat — so the tenant's answers/progress started landing in the owner's
/// Telegram. The legit admin case (`user:web-api` ↔ IM) is unchanged and
/// covered by `gateway_web_owned_session_visible_from_im`.
#[tokio::test]
async fn gateway_tenant_web_session_is_hidden_from_admin_im_bot() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join(".patele"),
        projects_root: tmp.path().join("projects"),
    };
    std::fs::create_dir_all(&paths.root).unwrap();
    // Each identity owns its own project — nobody borrows the daemon default.
    seed_owned_project(&paths, "alpha", Some("user:uaaa"));
    seed_owned_project(&paths, "ops", Some("user:web-api"));
    let mut gateway = Gateway::new(fake.clone(), "alpha", paths.projects_root.join("alpha"));
    gateway.enable_project_creation(paths.clone());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("telegram", ["339498819".to_string()]);
    let mut events = gateway.subscribe_events();

    // Tenant uaaa creates a session on ITS web console → owner user:uaaa.
    gateway
        .handle_text("web", "uaaa", "uaaa", "/new pi reviewer")
        .await
        .unwrap();

    // The owner's global Telegram bot must NOT list it …
    let seen = list_text(
        &mut gateway,
        &mut events,
        "telegram",
        "339498819",
        "rob",
        "/sessions",
    )
    .await;
    // The owner's bot sees an empty fleet — and its banner names ITS OWN
    // project (`ops`), never the tenant's `alpha`.
    assert_eq!(
        seen,
        vec!["📁 当前项目: ops\n暂无会话 —— /new 开一个"],
        "a tenant's web session must not reach the admin/global IM bot: {seen:?}"
    );

    // … and must not be able to ADDRESS it (which is what re-points
    // `reply_to` and starts the cross-user push). Reads as unknown, so the
    // sid's existence leaks nothing either.
    let used = gateway
        .handle_text("telegram", "339498819", "rob", "/use s1")
        .await
        .unwrap();
    assert_eq!(
        used,
        vec!["unknown session for this chat: s1\n↓ 查看状态 → /status"]
    );

    // Another TENANT's web console is equally blind to it.
    let other_tenant = gateway
        .handle_text("web", "ubbb", "ubbb", "/sessions")
        .await
        .unwrap();
    assert!(
        !other_tenant.iter().any(|m| m.contains("s1")),
        "one tenant's console must not see another's sessions: {other_tenant:?}"
    );

    // The owner keeps their own web console pool (no over-correction).
    gateway
        .handle_text("web", "web-api", "web-api", "/new pi api")
        .await
        .unwrap();
    let admin_sees = list_text(
        &mut gateway,
        &mut events,
        "telegram",
        "339498819",
        "rob",
        "/sessions",
    )
    .await;
    assert!(
        admin_sees.iter().any(|m| m.contains("s2")),
        "the admin bot still drives its OWN web console sessions: {admin_sees:?}"
    );
}

/// v0.8.18 (owner) — IM `/new` with NO role token creates a ROLELESS session
/// (bare pi). `terminal` is a flag, never mistaken for a role, so
/// `/new pi` and `/new pi terminal` are both roleless; an explicit role
/// still works.
#[tokio::test]
async fn gateway_new_without_role_is_roleless() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    gateway
        .handle_text("tg", "c1", "u1", "/new pi")
        .await
        .unwrap();
    gateway
        .handle_text("tg", "c1", "u1", "/new pi terminal")
        .await
        .unwrap();
    gateway
        .handle_text("tg", "c1", "u1", "/new pi reviewer")
        .await
        .unwrap();

    let views = gateway.session_views();
    let s1 = views.iter().find(|v| v.sid == "s1").expect("s1");
    let s2 = views.iter().find(|v| v.sid == "s2").expect("s2");
    let s3 = views.iter().find(|v| v.sid == "s3").expect("s3");
    assert_eq!(s1.role, "", "/new pi → roleless");
    assert_eq!(
        s2.role, "",
        "/new pi terminal → roleless (terminal is a flag)"
    );
    assert_eq!(
        s2.permission_mode, "skip",
        "managed sessions always use skip"
    );
    assert_eq!(s3.role, "reviewer", "/new pi reviewer → explicit role");
}

/// CLI-ENVTEST-1: the wait is set on the gateway, not in the process
/// environment — the old `set_var`/`remove_var` pair raced every sibling
/// test in this binary, and any turn that ran while it was in force
/// silently used a 20× wider window.
#[tokio::test]
async fn gateway_reply_wait_can_capture_realistic_delayed_event() {
    let fake = Arc::new(FakeAdapter::new_with_event_delay(
        AgentVendor::Pi,
        std::time::Duration::from_millis(25),
    ));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway.set_reply_wait(std::time::Duration::from_millis(100));

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let replies = gateway
        .handle_text("mock", "chat-1", "alice", "hi after delay")
        .await
        .unwrap();

    assert_eq!(replies, vec!["alpha-reviewer-s1 echo: hi after delay"]);
}

#[tokio::test]
async fn gateway_commands_switch_project_and_session() {
    let fake = Arc::new(FakeAdapter::default());
    // v0.8.22 P0-3/P0-4 — isolated tempdirs (see
    // `gateway_sessions_shows_model_and_context` for why the shared
    // "/tmp/alpha"/"/tmp/beta" literals are unsafe now that `/sessions`
    // also reads on-disk history).
    let tmp_alpha = tempfile::TempDir::new().unwrap();
    let tmp_beta = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp_alpha.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    gateway.register_project("beta", tmp_beta.path());

    let projects = gateway
        .handle_text("mock", "chat-1", "alice", "/projects")
        .await
        .unwrap();
    assert_eq!(projects, vec!["alpha\nbeta"]);

    let cd = gateway
        .handle_text("mock", "chat-1", "alice", "/cd beta")
        .await
        .unwrap();
    assert_eq!(
        cd,
        vec!["project set to beta (next message starts a session there)\n↓ 本项目会话 → /sessions"]
    );

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi api")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    // v0.8.22 P0-3 — ordered by last_active desc: s2 (spawned after s1)
    // sorts first.
    let sessions = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(sessions, vec!["📁 当前项目: beta\ns2 pi\ns1 pi"]);

    let use_first = gateway
        .handle_text("mock", "chat-1", "alice", "/use s1")
        .await
        .unwrap();
    assert_eq!(use_first, vec!["using session s1\n↓ 查看状态 → /status"]);
    let replies = gateway
        .handle_text("mock", "chat-1", "alice", "ping")
        .await
        .unwrap();
    assert_eq!(replies, vec!["beta-api-s1 echo: ping"]);
}

#[tokio::test]
async fn gateway_routes_two_projects_and_sessions_matrix() {
    // Single-vendor fork: every session assembles through one pi fake.
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let factory = {
        let fake = Arc::clone(&fake);
        Arc::new(
            move |_vendor, _protocol| -> Arc<dyn HarnessAdapter + Send + Sync> { fake.clone() },
        )
    };
    // v0.8.22 P0-3/P0-4 — isolated tempdirs (see
    // `gateway_sessions_shows_model_and_context` for why the shared
    // "/tmp/alpha"/"/tmp/beta" literals are unsafe now that `/sessions`
    // also reads on-disk history).
    let tmp_alpha = tempfile::TempDir::new().unwrap();
    let tmp_beta = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new_with_factory(factory, "alpha", tmp_alpha.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string(), "chat-2".to_string()]);
    gateway.register_project("beta", tmp_beta.path());

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi docs")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/cd beta")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi api")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi qa")
        .await
        .unwrap();

    // `all` lists the full cross-project fleet (default `/sessions` would now
    // scope to the current project, `beta`). v0.8.22 P0-3 — ordered by
    // last_active desc: s4 (most recently spawned) first, s1 last.
    let sessions = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions all")
        .await
        .unwrap();
    assert_eq!(
        sessions,
        vec!["📁 当前项目: beta\ns4 pi\ns3 pi\ns2 pi\ns1 pi"]
    );
    let projects = gateway
        .handle_text("mock", "chat-1", "alice", "/projects")
        .await
        .unwrap();
    assert_eq!(projects, vec!["alpha\nbeta"]);

    let alpha_reply = gateway
        .handle_text("mock", "chat-1", "alice", "@reviewer alpha ping")
        .await
        .unwrap();
    assert_eq!(alpha_reply, vec!["alpha-reviewer-s1 echo: alpha ping"]);
    let beta_reply = gateway
        .handle_text("mock", "chat-1", "alice", "@api beta ping")
        .await
        .unwrap();
    assert_eq!(beta_reply, vec!["beta-api-s3 echo: beta ping"]);

    // chat-2 uses a distinct role → its own pane/session (a same
    // (project, role) would dedup onto the shared pane).
    gateway
        .handle_text("mock", "chat-2", "bob", "/new pi security")
        .await
        .unwrap();
    let isolated = gateway
        .handle_text("mock", "chat-2", "bob", "same text")
        .await
        .unwrap();
    assert_eq!(isolated, vec!["alpha-security-s5 echo: same text"]);
}

/// In this fork every session is pi, so directives route by SESSION —
/// each one reaches the adapter its session was spawned with — not by
/// vendor: a bare directive hits the current session, `@reviewer /clear`
/// hits the reviewer's.
#[tokio::test]
async fn gateway_sessions_route_directives_to_their_own_adapter() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi api")
        .await
        .unwrap();

    // Directives route to the CURRENT session's adapter via
    // `handle_directive` (no more gateway vendor branch / SystemDirective).
    // The FakeAdapter echoes `<id> directive: <name>` as a `Done` receipt.
    let compact = gateway
        .handle_text("mock", "chat-1", "alice", "/compact")
        .await
        .unwrap();
    assert_eq!(compact, vec!["alpha-api-s2 directive: compact"]);
    let review = gateway
        .handle_text("mock", "chat-1", "alice", "/review")
        .await
        .unwrap();
    assert_eq!(review, vec!["alpha-api-s2 directive: review"]);
    // `@reviewer /clear` explicitly routes the directive to the s1
    // adapter. (The real pi adapter handles /clear its own way; that is
    // asserted in the adapter tests, not against this fake.)
    let reviewer_clear = gateway
        .handle_text("mock", "chat-1", "alice", "@reviewer /clear")
        .await
        .unwrap();
    assert_eq!(reviewer_clear, vec!["alpha-reviewer-s1 directive: clear"]);

    // The one adapter saw every directive, each addressed to its own
    // session (by id + name, in call order).
    let dirs: Vec<(String, String)> = fake
        .directives
        .lock()
        .await
        .iter()
        .map(|(id, d)| (id.clone(), d.name.clone()))
        .collect();
    assert_eq!(
        dirs,
        vec![
            ("alpha-api-s2".to_string(), "compact".to_string()),
            ("alpha-api-s2".to_string(), "review".to_string()),
            ("alpha-reviewer-s1".to_string(), "clear".to_string()),
        ]
    );
}

/// Concept lock (arch-refactor §8 / T1): the gateway renders each
/// non-choice `DirectiveOutcome` straight back as the reply text.
#[tokio::test]
async fn gateway_renders_each_directive_outcome() {
    for (outcome, expected) in [
        (
            DirectiveOutcome::Done {
                receipt: "done!".into(),
            },
            "done!",
        ),
        (
            DirectiveOutcome::Rejected {
                reason: "nope".into(),
            },
            "nope",
        ),
        (
            DirectiveOutcome::Redirect {
                hint: "use /new".into(),
            },
            "use /new",
        ),
    ] {
        let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
        fake.directive_script.lock().await.push_back(outcome);
        let proj = tempfile::TempDir::new().unwrap();
        let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
            .await
            .unwrap();
        let reply = gateway
            .handle_text("mock", "chat-1", "alice", "/anything")
            .await
            .unwrap();
        assert_eq!(reply, vec![expected.to_string()]);
    }
}

#[tokio::test]
async fn im_model_receipt_appends_status_hint() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    fake.directive_script
        .lock()
        .await
        .push_back(DirectiveOutcome::Done {
            receipt: "已切换 model → opus（live）".into(),
        });
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    let replies = gateway
        .handle_text("mock", "chat-1", "alice", "/model opus")
        .await
        .unwrap();
    assert_eq!(
        replies,
        vec!["已切换 model → opus（live）\n↓ 查看状态 → /status"]
    );
}

#[tokio::test]
async fn web_model_receipt_stays_byte_identical() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    fake.directive_script
        .lock()
        .await
        .push_back(DirectiveOutcome::Done {
            receipt: "已切换 model → opus（live）".into(),
        });
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway
        .handle_text("web", "web-api", "web-api", "/new pi reviewer")
        .await
        .unwrap();

    let replies = gateway
        .handle_text("web", "web-api", "web-api", "/model opus")
        .await
        .unwrap();
    assert_eq!(replies, vec!["已切换 model → opus（live）"]);
}

/// IM `/model` / `/effort` switches persist to `meta.json` (the session
/// SoT), so an idle-release / restart / resume replays them — matching what
/// the web model menu already did. Before this, the IM leg applied the
/// directive but left `meta.json` frozen at spawn, so a resume silently
/// retuned the session (the same split web-typed `/model` had).
#[tokio::test]
async fn im_model_and_effort_persist_to_meta() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    fake.directive_script
        .lock()
        .await
        .push_back(DirectiveOutcome::Done {
            receipt: "Pi model set to opus".into(),
        });
    fake.directive_script
        .lock()
        .await
        .push_back(DirectiveOutcome::Done {
            receipt: "Pi effort set to max".into(),
        });
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    gateway
        .handle_text("mock", "chat-1", "alice", "/model opus")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/effort max")
        .await
        .unwrap();

    let meta = read_session_meta(proj.path(), "s1").expect("meta written");
    assert_eq!(meta.model.as_deref(), Some("opus"));
    assert_eq!(meta.observed_model.as_deref(), Some("opus"));
    assert_eq!(meta.effort.as_deref(), Some("max"));
}

/// IM `/delete <sid>` removes the session record: `meta.json` (the list
/// entry), the live-map entry and the catalog trace are all gone. Mirrors
/// the web `DELETE /api/v1/sessions/{sid}` through the shared entry — the
/// door the daemon routes `/delete` to (deletion closes the process off
/// the gateway lock, so it cannot run inline).
#[tokio::test]
async fn im_delete_removes_the_session_record() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let gw = Gateway::new(fake, "alpha", proj.path());
    let gateway = Arc::new(tokio::sync::Mutex::new(gw));

    gateway
        .lock()
        .await
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    assert!(read_session_meta(proj.path(), "s1").is_ok(), "meta written");

    let replies = Gateway::handle_message_shared(
        Arc::clone(&gateway),
        "mock",
        "chat-1",
        "alice",
        None,
        "m1",
        "/delete s1",
        &[],
        None,
    )
    .await
    .unwrap();
    assert!(
        replies[0].contains("deleted session s1"),
        "receipt: {replies:?}"
    );

    // The record is gone: no meta.json (the list entry), no live session,
    // no catalog trace.
    assert!(
        read_session_meta(proj.path(), "s1").is_err(),
        "meta removed"
    );
    let guard = gateway.lock().await;
    assert!(!guard.sessions.contains_key("s1"));
    assert!(guard
        .session_catalog
        .find_or_load("s1", &guard.projects)
        .is_none());
}

/// Concept lock (arch-refactor §8-4 + §8-5): a `NeedsChoice` registers a
/// pending interaction + renders numbered options; a callback
/// `"{token}:{idx}"` resolves to the real option id and re-enters
/// `handle_directive` with the choice (the Telegram-callback inbound form).
#[tokio::test]
async fn gateway_needschoice_resolves_by_callback() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    fake.directive_script
        .lock()
        .await
        .push_back(DirectiveOutcome::NeedsChoice(ChoicePrompt {
            token: "t1".into(),
            title: "Pick a model".into(),
            options: vec![
                ChoiceOption {
                    id: "opt-a".into(),
                    label: "Model A".into(),
                },
                ChoiceOption {
                    id: "opt-b".into(),
                    label: "Model B".into(),
                },
            ],
            multi: false,
        }));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    // Bare directive → NeedsChoice → numbered-text prompt (sink-less).
    let prompt = gateway
        .handle_text("mock", "chat-1", "alice", "/model")
        .await
        .unwrap();
    assert_eq!(prompt.len(), 1);
    assert!(prompt[0].contains("Pick a model"));
    assert!(prompt[0].contains("1) Model A"));
    assert!(prompt[0].contains("2) Model B"));

    // Telegram callback for option index 1 (`Model B`).
    gateway
        .handle_message(
            "mock",
            "chat-1",
            "alice",
            None,
            "",
            "",
            &[],
            Some(&ChoiceReply {
                data: "t1:1".into(),
            }),
        )
        .await
        .unwrap();

    // The directive re-entered with the resolved real option id.
    let dirs = fake.directives.lock().await;
    assert_eq!(dirs.len(), 2, "first call + choice re-entry");
    assert_eq!(dirs[0].1.choice, None);
    assert_eq!(
        dirs[1].1.choice,
        Some(ChoiceSelection {
            token: "t1".into(),
            ids: vec!["opt-b".into()],
            free_text: None,
        })
    );
}

/// A numeric short-reply resolves the same pending choice (1-based).
#[tokio::test]
async fn gateway_needschoice_resolves_by_numeric() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    fake.directive_script
        .lock()
        .await
        .push_back(DirectiveOutcome::NeedsChoice(ChoicePrompt {
            token: "tok".into(),
            title: "Pick".into(),
            options: vec![
                ChoiceOption {
                    id: "first".into(),
                    label: "First".into(),
                },
                ChoiceOption {
                    id: "second".into(),
                    label: "Second".into(),
                },
            ],
            multi: false,
        }));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/personality")
        .await
        .unwrap();
    // Reply "2" → the second option.
    gateway
        .handle_text("mock", "chat-1", "alice", "2")
        .await
        .unwrap();
    let dirs = fake.directives.lock().await;
    assert_eq!(
        dirs.last().unwrap().1.choice,
        Some(ChoiceSelection {
            token: "tok".into(),
            ids: vec!["second".into()],
            free_text: None,
        })
    );
}

/// The short aliases `/project`, `/list`, `/thinking` funnel into their
/// canonical spellings — `/project` == `/projects` and `/list` == `/sessions`
/// (gateway commands, normalized in `handle_command`), while `/thinking` is a
/// vendor directive forwarded verbatim as `thinking` (the adapter maps it to
/// `set_thinking_level`, same as `/effort`).
#[tokio::test]
async fn gateway_command_aliases_funnel_to_their_canonical_spellings() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    // `/project` and `/projects` are the same project-list reply.
    let alias = gateway
        .handle_text("mock", "chat-1", "alice", "/project")
        .await
        .unwrap();
    let canonical = gateway
        .handle_text("mock", "chat-1", "alice", "/projects")
        .await
        .unwrap();
    assert_eq!(alias, canonical, "/project must equal /projects");
    assert!(!alias.is_empty(), "/project lists projects");

    // `/list` and `/sessions` are the same session-list reply.
    let alias = gateway
        .handle_text("mock", "chat-1", "alice", "/list")
        .await
        .unwrap();
    let canonical = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(alias, canonical, "/list must equal /sessions");
    assert!(!alias.is_empty(), "/list lists sessions");

    // `/thinking` is a vendor passthrough directive named `thinking`.
    gateway
        .handle_text("mock", "chat-1", "alice", "/thinking")
        .await
        .unwrap();
    let dirs = fake.directives.lock().await;
    assert_eq!(
        dirs.last().unwrap().1.name,
        "thinking",
        "bare /thinking is forwarded as a `thinking` directive"
    );
}

/// `/history` peeks a session's transcript without spawning or mutating —
/// it reads `turns.jsonl` for the current (bare) or a named sid, and refuses
/// a sid the chat cannot access.
#[tokio::test]
async fn gateway_history_peeks_the_transcript() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    // A real turn writes to turns.jsonl (mirrored on submit).
    gateway
        .handle_text("mock", "chat-1", "alice", "hello there")
        .await
        .unwrap();

    // Bare /history reads the current session's transcript.
    let history = gateway
        .handle_text("mock", "chat-1", "alice", "/history")
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert!(
        history[0].contains("hello there"),
        "/history should show the user turn: {:?}",
        history[0]
    );

    // A named sid with no meta.json is refused.
    let unknown = gateway
        .handle_text("mock", "chat-1", "alice", "/history s999")
        .await
        .unwrap();
    assert_eq!(unknown, vec!["unknown session for this chat: s999"]);
}

/// Concept lock (arch-refactor §8-9): a multi-line message that merely
/// starts with `/` is ordinary text, never a directive.
#[tokio::test]
async fn gateway_multiline_slash_is_user_text() {
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/path/to/file\nplease read this")
        .await
        .unwrap();
    // Routed as UserText (submit_turn), not as a directive.
    assert!(fake.directives.lock().await.is_empty());
    let subs = fake.submissions.lock().await;
    assert_eq!(subs.len(), 1);
    assert!(subs[0].1.starts_with("/path/to/file"));
}

#[tokio::test]
async fn gateway_at_bot_switches_session_without_cross_chat_leakage() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi api")
        .await
        .unwrap();
    // chat-2 spawns its own session (here a distinct role). v0.8.8 F1 — every
    // /new mints a fresh sid regardless of (project, role), so cross-chat
    // isolation is per-session by construction; this test happens to use
    // distinct roles for readable echo assertions.
    gateway
        .handle_text("mock", "chat-2", "bob", "/new pi qa")
        .await
        .unwrap();

    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "@reviewer check this")
        .await
        .unwrap();
    assert_eq!(reply, vec!["alpha-reviewer-s1 echo: check this"]);

    let other = gateway
        .handle_text("mock", "chat-2", "bob", "same text")
        .await
        .unwrap();
    assert_eq!(other, vec!["alpha-qa-s3 echo: same text"]);
}

#[tokio::test]
async fn gateway_persistence_restores_routes_and_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    // Project dirs under the tempdir so each session's meta.json (the
    // Wave-2 SoT the restart rebuilds from) is isolated + auto-cleaned.
    let alpha = tmp.path().join("alpha");
    let beta = tmp.path().join("beta");
    std::fs::create_dir_all(&alpha).unwrap();
    std::fs::create_dir_all(&beta).unwrap();
    let fake = Arc::new(FakeAdapter::default());

    let original_secret_s1;
    let original_secret_s2;
    {
        let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.clone());
        // The owner's own chat(s): named in the bot allowlist ⇒ operator.
        gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
        gateway.register_project("beta", beta.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/cd beta")
            .await
            .unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
            .await
            .unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
            .await
            .unwrap();
        original_secret_s1 = gateway.sessions.get("s1").unwrap().secret.clone();
        original_secret_s2 = gateway.sessions.get("s2").unwrap().secret.clone();
        assert_eq!(original_secret_s1.len(), 32);
        assert_eq!(original_secret_s2.len(), 32);
        assert_ne!(original_secret_s1, original_secret_s2);
    }

    let mut restored = Gateway::new(fake.clone(), "alpha", alpha);
    restored.register_project("beta", beta);
    restored.enable_persistence(tmp.path()).unwrap();
    // `load_state` restores routing (sync); the boot pass only RECONCILES —
    // it spawns nothing, because spawning never touches the model and so
    // buys no warm cache, only N resident vendor processes.
    restored.reconcile_restored_sessions().await;
    assert!(
        !restored.is_session_live("s1") && !restored.is_session_live("s2"),
        "a restart must not re-spawn a vendor process for every sid"
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "boot spawns nothing: only the 2 original creates"
    );

    // The chat's FOCUS survives, pointing at a RELEASED session — that is
    // what makes the next plain message land on the SAME sid instead of
    // minting a new one.
    assert_eq!(
        restored
            .current_session
            .values()
            .first()
            .map(String::as_str),
        Some("s2")
    );

    // v0.8.22 P0-3 — ordered by last_active desc: s2 (spawned after s1,
    // pre-restart) sorts first. Both are listed, marked 💤 released.
    let sessions = restored
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(sessions, vec!["📁 当前项目: beta\ns2 pi 💤\ns1 pi 💤"]);

    assert_eq!(
        restored
            .handle_text("mock", "chat-1", "alice", "/use s1")
            .await
            .unwrap(),
        vec!["resumed session s1\n↓ 查看状态 → /status"]
    );
    let reply_s1 = restored
        .handle_text("mock", "chat-1", "alice", "after restart")
        .await
        .unwrap();
    assert_eq!(reply_s1, vec!["beta-reviewer-s1 echo: after restart"]);

    assert_eq!(
        restored
            .handle_text("mock", "chat-1", "alice", "/use s2")
            .await
            .unwrap(),
        vec!["resumed session s2\n↓ 查看状态 → /status"]
    );
    let reply_s2 = restored
        .handle_text("mock", "chat-1", "alice", "after restart two")
        .await
        .unwrap();
    assert_eq!(reply_s2, vec!["beta-reviewer-s2 echo: after restart two"]);
    // 2 original creates + 2 on-demand resumes (one per `/use`) — the
    // vendor process is paid for when someone actually drives the session.
    assert_eq!(fake.starts.load(Ordering::SeqCst), 4);

    // v0.8.21 Wave-2 — the cto-gate secret is NOT persisted; a cold resume
    // MINTS a fresh one (the prior child died with the prior process, so
    // its secret is gone). The re-spawned child's env gets this new value,
    // so pane-env + the gate map stay in lockstep at a fresh 32-char secret
    // that differs from the pre-restart one.
    let restored_s1 = restored.sessions.get("s1").unwrap().secret.clone();
    let restored_s2 = restored.sessions.get("s2").unwrap().secret.clone();
    assert_eq!(restored_s1.len(), 32);
    assert_eq!(restored_s2.len(), 32);
    assert_ne!(
        restored_s1, original_secret_s1,
        "secret is re-minted on cold resume, not persisted"
    );
    assert_ne!(
        restored_s2, original_secret_s2,
        "secret is re-minted on cold resume, not persisted"
    );

    // v0.9.0 W5 (real-machine smoke fix) — the per-session secret is NOT
    // persisted; a cold resume MINTS a fresh one and the re-spawned
    // child's env gets it. This fork drives pi only, and pi consumes the
    // MCP endpoint through its bridge env (no curated mcp.json), so the
    // durable check is the spawn itself: each resume's child must carry
    // the FRESH secret, and a pi session must NOT leave an mcp.json
    // carrying a (stale or fresh) bearer behind.
    let secrets = fake.spawn_secrets.lock().await;
    assert_eq!(secrets.len(), 4, "2 creates + 2 resumes: {secrets:?}");
    assert_eq!(
        secrets[2], restored_s1,
        "the /use s1 resume spawned with the fresh secret"
    );
    assert_eq!(
        secrets[3], restored_s2,
        "the /use s2 resume spawned with the fresh secret"
    );
    drop(secrets);
    for sid in ["s1", "s2"] {
        let mcp = tmp
            .path()
            .join("beta")
            .join(".patele")
            .join("chat")
            .join(sid)
            .join("mcp.json");
        assert!(
            !mcp.exists(),
            "{sid} is a pi session: the secret rides the bridge env, not a curated mcp.json"
        );
    }
}

/// Guards the fix for the incident where a breaking routing-schema jump
/// (or any other loss of `routing.json`) made a live chat session read as
/// "vanished": with no routing.json to load, `load_state` must fall back
/// to each project's `meta.json`, so the session is findable again via
/// `/sessions` + `/use` instead of gone for good.
#[tokio::test]
async fn gateway_recovers_live_sessions_from_meta_when_routing_json_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let beta = tmp.path().join("beta");
    std::fs::create_dir_all(&beta).unwrap();
    let fake = Arc::new(FakeAdapter::default());

    {
        let mut gateway = Gateway::new(fake.clone(), "beta", beta.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        gateway
            .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
            .await
            .unwrap();
    }

    // Simulate the incident: routing.json is gone (never written yet under
    // the new schema, or lost some other way), but the session's meta.json
    // — an independent per-project file — is untouched.
    std::fs::remove_file(crate::routing_state_path_in(tmp.path())).unwrap();
    assert!(patele_harness::execution::session_meta::session_meta_path(&beta, "s1").exists());

    let mut restored = Gateway::new(fake.clone(), "beta", beta);
    restored.enable_persistence(tmp.path()).unwrap();
    restored.reconcile_restored_sessions().await;

    // s1 is listed — not silently gone — even though routing.json never
    // said so. It is RELEASED (a restart holds no process for it), and the
    // chat's FOCUS wasn't (and can't losslessly be) restored, so `/use` is
    // still needed once; that resumes the SAME sid.
    let sessions = restored
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(sessions, vec!["📁 当前项目: beta\ns1 pi 💤"]);

    assert_eq!(
        restored
            .handle_text("mock", "chat-1", "alice", "/use s1")
            .await
            .unwrap(),
        vec!["resumed session s1\n↓ 查看状态 → /status"]
    );
    let reply = restored
        .handle_text("mock", "chat-1", "alice", "after routing.json loss")
        .await
        .unwrap();
    assert_eq!(
        reply,
        vec!["beta-reviewer-s1 echo: after routing.json loss"]
    );
}

/// v0.8.8 F1 (acceptance b) — sids are stable AND never reused across a
/// daemon restart, even after a session is stopped. Concretely: spawn two
/// SAME-role sessions (s1 + s2), stop s1, then rebuild the Gateway from the
/// persisted state. The reload must (1) bring s2 back as RELEASED and
/// resumable while s1 stays STOPPED (proving the load_state seen-panes
/// collapse is gone — both same-role records survive independently) and
/// (2) resume the monotonic counter so the NEXT create is s3, never
/// recycling the freed s1. (next_session is persisted, so non-reuse holds
/// by construction.)
#[tokio::test]
async fn sid_stable_and_not_reused_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    // Project dir under the tempdir so the sessions' meta.json (Wave-2 SoT)
    // is isolated — the restart rebuilds the live set from it.
    let project_dir = tmp.path().join("alpha-reuse");
    std::fs::create_dir_all(&project_dir).unwrap();
    let fake = Arc::new(FakeAdapter::default());

    {
        let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        // Two SAME-role sessions → s1 + s2 (no dedup post-F1).
        let s1 = gateway
            .create_session_api(
                "alpha".into(),
                "reviewer".into(),
                AgentVendor::Pi,
                patele_harness::PermissionMode::Skip,
            )
            .await
            .unwrap();
        let s2 = gateway
            .create_session_api(
                "alpha".into(),
                "reviewer".into(),
                AgentVendor::Pi,
                patele_harness::PermissionMode::Skip,
            )
            .await
            .unwrap();
        assert_eq!((s1.as_str(), s2.as_str()), ("s1", "s2"));
        // Free s1 (persists the removal from live_sids + the bumped counter).
        gateway.stop_session_detached("s1").await.unwrap();
        assert!(gateway.session_resolve("s1").is_none());
        assert!(gateway.session_resolve("s2").is_some());
    }

    // Rebuild from the same on-disk state (routing.json + next-sid + meta).
    let mut restored = Gateway::new(fake.clone(), "alpha", project_dir);
    restored.enable_persistence(tmp.path()).unwrap();
    restored.reconcile_restored_sessions().await;
    assert_eq!(
        restored.session_residency("s2"),
        Some("released"),
        "the surviving same-role session comes back resumable after restart"
    );
    assert_eq!(
        restored.session_residency("s1"),
        Some("stopped"),
        "the stopped session must not resurrect (history only)"
    );
    assert!(
        restored
            .released_session_views(None)
            .iter()
            .map(|v| v.sid.clone())
            .eq(["s2".to_string()]),
        "only s2 is listed as released"
    );
    // The NEXT create resumes the counter → s3, NEVER recycling s1.
    let s3 = restored
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(
        s3, "s3",
        "the monotonic sid counter must persist — the freed s1 is never reused"
    );
}

/// v0.8.21 Wave-2 — the monotonic sid counter lives in its OWN file
/// (`state/sessions/next-sid`), NOT derived from `max(meta sid)` and NOT
/// inside routing.json. So even if routing.json AND every `meta.json` are
/// wiped (a state purge / `rm -rf .patele/chat`), the next create never
/// RE-USES a freed sid — the "sid monotonic, never reused" red line holds
/// independently of the routing table and the session history on disk.
#[tokio::test]
async fn next_sid_monotonic_survives_routing_and_meta_wipe() {
    let tmp = tempfile::tempdir().unwrap();
    let project_dir = tmp.path().join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    let fake = Arc::new(FakeAdapter::default());
    {
        let mut gateway = Gateway::new(fake.clone(), "alpha", project_dir.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        for _ in 0..3 {
            gateway
                .create_session_api(
                    "alpha".into(),
                    "reviewer".into(),
                    AgentVendor::Pi,
                    patele_harness::PermissionMode::Skip,
                )
                .await
                .unwrap();
        }
        // s1, s2, s3 created → the next-sid counter file now reads 3.
    }
    // Wipe BOTH the routing snapshot AND every session's meta.json, leaving
    // ONLY the next-sid counter file behind.
    let _ = std::fs::remove_file(crate::routing_state_path_in(tmp.path()));
    let _ = std::fs::remove_dir_all(project_dir.join(".patele").join("chat"));

    let mut restored = Gateway::new(fake.clone(), "alpha", project_dir);
    restored.enable_persistence(tmp.path()).unwrap();
    // Nothing to rebuild (routing + meta gone) — but the counter survives.
    restored.reconcile_restored_sessions().await;
    let next = restored
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap();
    assert_eq!(
        next, "s4",
        "next-sid persists independently of routing.json + meta.json — a wiped \
         state must never recycle s1/s2/s3"
    );
}

#[test]
fn reconcile_chat_sessions_free_fn_splits_tracked_and_orphans() {
    let tracked: std::collections::BTreeSet<String> =
        [patele_harness::chat_session_name("dev-foo", "alice")]
            .into_iter()
            .collect();
    let live = vec![
        patele_harness::chat_session_name("dev-foo", "alice"), // tracked
        patele_harness::chat_session_name("ghost-proj", "zombie"), // orphan
        "patele-chat-".to_string(),                            // unparseable → dropped
    ];
    let inv = reconcile_chat_sessions(&tracked, &live);
    assert_eq!(inv.tracked, vec!["patele-chat-dev-foo-alice".to_string()]);
    assert_eq!(inv.orphans.len(), 1);
    assert_eq!(inv.orphans[0].slug, "ghost-proj");
    // v0.8.8 F1 — the trailing segment parses as the sid (not a role).
    assert_eq!(inv.orphans[0].sid, "zombie");
    assert_eq!(inv.orphans[0].name, "patele-chat-ghost-proj-zombie");
}

#[test]
fn tracked_chat_session_names_empty_when_state_file_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist.json");
    assert!(tracked_chat_session_names(&missing).unwrap().is_empty());
}

#[tokio::test]
async fn tracked_chat_session_names_reads_persisted_canonical_names() {
    let tmp = tempfile::tempdir().unwrap();
    // v0.8.21 Wave-2 — the out-of-process reader enumerates projects from
    // config.yaml under the patele_root, then resolves each routing.json
    // live sid to its meta.json. So register the project in config + spawn.
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    let beta = tmp.path().join("beta");
    std::fs::create_dir_all(&beta).unwrap();
    patele_core::config::upsert_project(
        &root,
        patele_core::config::ProjectEntry {
            slug: "beta".to_string(),
            path: beta.clone(),
            host: patele_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".to_string(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "beta", beta);
    gateway.enable_persistence(&root).unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();

    // v0.8.8 F1 — the canonical pane name is keyed by the session sid
    // (`s1`), not the role: a same-role second session would otherwise
    // collide on one name. The first `/new` minted s1.
    let names = tracked_chat_session_names(&root).unwrap();
    assert!(
        names.contains("patele-chat-beta-s1"),
        "expected sid-keyed canonical chat-session name, got {names:?}"
    );
}

#[test]
fn tracked_chat_sessions_empty_when_state_file_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist.json");
    assert!(tracked_chat_sessions(&missing).unwrap().is_empty());
}

#[tokio::test]
async fn tracked_chat_sessions_projects_vendor_role_sid() {
    // v0.8.8 B4/F3 — spawn two sessions (differing only by role) through
    // the gateway, persist, then read the flat rows back out-of-process.
    // Wave-2: the reader resolves routing.json live_sids ⋈ each session's
    // meta.json, enumerating project dirs from config.yaml under the
    // patele_root. This fork spawns pi only, so BOTH rows carry vendor
    // `pi` — the role is what distinguishes them.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    let alpha = tmp.path().join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    patele_core::config::upsert_project(
        &root,
        patele_core::config::ProjectEntry {
            slug: "alpha".to_string(),
            path: alpha.clone(),
            host: patele_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".to_string(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha);
    gateway.enable_persistence(&root).unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi builder")
        .await
        .unwrap();

    let rows = tracked_chat_sessions(&root).unwrap();
    assert_eq!(rows.len(), 2, "expected two tracked rows, got {rows:?}");

    let reviewer = rows
        .iter()
        .find(|r| r.role == "reviewer")
        .expect("reviewer row");
    assert_eq!(reviewer.vendor, "pi");
    assert_eq!(reviewer.permission_mode, "skip");
    assert!(reviewer.sid.starts_with('s'), "sid shape: {}", reviewer.sid);
    assert_eq!(reviewer.project, "alpha");

    let builder = rows
        .iter()
        .find(|r| r.role == "builder")
        .expect("builder row");
    assert_eq!(builder.vendor, "pi", "this fork spawns pi only");
}

#[tokio::test]
async fn gateway_registered_bot_template_spawns_on_demand() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "default", proj.path());
    gateway.register_bot_template(
        &BotRegistration {
            workflow_slug: "alpha".to_string(),
            role: "lead".to_string(),
            vendor: AgentVendor::Pi,
            persona_id: None,
            im_platform: "mock".to_string(),
            im_chat_id: "chat-1".to_string(),
            chat_handle: None,
            project_dir: None,
            created_at: chrono::Utc::now(),
        },
        proj.path().join("alpha"),
    );

    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "hello")
        .await
        .unwrap();

    assert_eq!(reply, vec!["alpha-lead-s1 echo: hello"]);
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gateway_registered_bot_templates_keep_ambiguous_dm_out_of_sessions() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "default", proj.path());
    for role in ["lead", "reviewer"] {
        gateway.register_bot_template(
            &BotRegistration {
                workflow_slug: format!("alpha-{role}"),
                role: role.to_string(),
                vendor: AgentVendor::Pi,
                persona_id: None,
                im_platform: "mock".to_string(),
                im_chat_id: "chat-1".to_string(),
                chat_handle: None,
                project_dir: None,
                created_at: chrono::Utc::now(),
            },
            proj.path().join(format!("alpha-{role}")),
        );
    }

    let ambiguous = gateway
        .handle_text("mock", "chat-1", "alice", "hello")
        .await
        .unwrap();
    assert_eq!(
        ambiguous,
        vec!["Multiple bots in this chat. Specify one: @lead @reviewer"]
    );

    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "@reviewer hello")
        .await
        .unwrap();
    assert_eq!(reply, vec!["alpha-reviewer-reviewer-s1 echo: hello"]);
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
}

/// (v0.8.5) A project registered in config.yaml AFTER the gateway started
/// — e.g. `patele init` while the daemon was already running — must be
/// addressable by /cd, not just the startup snapshot. Reproduces the
/// stale startup-only project registry bug.
#[tokio::test]
async fn gateway_cd_dynamically_loads_project_from_config() {
    use patele_core::config::{upsert_project, ProjectEntry};
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join(".patele"),
        projects_root: tmp.path().join("projects"),
    };
    std::fs::create_dir_all(&paths.root).unwrap();
    // A project the daemon never snapshotted — written straight to the
    // config registry, as `patele init` would after startup.
    let gamma_dir = paths.projects_root.join("dev-gamma");
    upsert_project(
        &paths.root,
        ProjectEntry {
            slug: "dev-gamma".to_string(),
            path: gamma_dir.clone(),
            host: patele_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".to_string(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();

    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    gateway.enable_project_creation(paths);

    // Not pre-registered in the in-memory map; /cd must reload it from
    // config.yaml on the miss (before the fix this returned
    // "unknown project: dev-gamma").
    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "/cd dev-gamma")
        .await
        .unwrap();
    assert!(
        reply.iter().any(|r| r.contains("project set to dev-gamma")),
        "expected /cd to resolve the config-only project, got {reply:?}"
    );
}

/// v0.8.8 bug-fix — `create_session_api` (the web `POST /sessions` path)
/// must resolve a project registered in config.yaml AFTER daemon start, the
/// same way `/cd` does. Repro: a successful web `POST /projects` (registry
/// write) immediately followed by `POST /sessions` used to fail "unknown
/// project: <slug>" because `start_session` read only the stale in-memory
/// cache. Mirrors `gateway_cd_dynamically_loads_project_from_config` but on
/// the API create path (`ensure_project_loaded` now runs before the lookup).
#[tokio::test]
async fn gateway_create_session_api_loads_project_from_config() {
    use patele_core::config::{upsert_project, ProjectEntry};
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join(".patele"),
        projects_root: tmp.path().join("projects"),
    };
    std::fs::create_dir_all(&paths.root).unwrap();
    // A bare project dir registered straight into config.yaml (as REST
    // `POST /projects` does) — NOT in the gateway's in-memory snapshot.
    let delta_dir = paths.projects_root.join("dev-delta");
    std::fs::create_dir_all(&delta_dir).unwrap();
    upsert_project(
        &paths.root,
        ProjectEntry {
            slug: "dev-delta".to_string(),
            path: delta_dir.clone(),
            host: patele_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".to_string(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();

    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    gateway.enable_project_creation(paths);

    // Before the fix this returned Err "unknown project: dev-delta".
    let sid = gateway
        .create_session_api(
            "dev-delta".to_string(),
            "cto".to_string(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .expect("create_session_api must resolve a config-registered project");
    assert!(sid.starts_with('s'), "expected an s<N> sid, got {sid}");
}

#[tokio::test]
async fn gateway_cd_switches_active_session_to_target_project() {
    let fake = Arc::new(FakeAdapter::default());
    // v0.8.22 P0-3/P0-4 — isolated tempdirs (see
    // `gateway_sessions_shows_model_and_context` for why the shared
    // "/tmp/alpha"/"/tmp/beta" literals are unsafe now that `/sessions`
    // also reads on-disk history).
    let tmp_alpha = tempfile::TempDir::new().unwrap();
    let tmp_beta = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp_alpha.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    gateway.register_project("beta", tmp_beta.path());

    // Active session s1 lives in project alpha.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let before = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(before, vec!["📁 当前项目: alpha\ns1 pi"]);

    // /cd to beta, where no session exists yet, clears the active session.
    let cd = gateway
        .handle_text("mock", "chat-1", "alice", "/cd beta")
        .await
        .unwrap();
    assert_eq!(
        cd,
        vec!["project set to beta (next message starts a session there)\n↓ 本项目会话 → /sessions"]
    );

    // The next plain message must route into a beta session, not back s1.
    // v0.9.0 neutralization — the implicit spawn is roleless (`beta--s2`).
    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "where am i")
        .await
        .unwrap();
    assert_eq!(reply, vec!["beta--s2 echo: where am i"]);

    // `all` shows both projects (default `/sessions` now scopes to `beta`).
    // v0.8.22 P0-3 — ordered by last_active desc: s2 (just spawned) sorts
    // before s1.
    let after = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions all")
        .await
        .unwrap();
    // s2's first plain message ("where am i") auto-titles it, but the title
    // now rides the switch BUTTON, not the text row (see
    // `session_switch_options`); s1 never sent a plain message, so it is
    // untitled either way. s2 is roleless → empty role field
    // (`s2 pi.beta`).
    assert_eq!(after, vec!["📁 当前项目: beta\ns2 pi\ns1 pi"]);
}

#[tokio::test]
async fn gateway_cd_adopts_existing_session_in_target_project() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    let beta_dir = tempfile::TempDir::new().unwrap();
    gateway.register_project("beta", beta_dir.path());

    // s1 in alpha; then /cd beta + /new makes s2 in beta.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/cd beta")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi api")
        .await
        .unwrap();

    // /cd back to alpha must deterministically re-adopt the existing s1.
    let cd_back = gateway
        .handle_text("mock", "chat-1", "alice", "/cd alpha")
        .await
        .unwrap();
    assert_eq!(
        cd_back,
        vec!["project set to alpha (switched to s1)\n↓ 本项目会话 → /sessions"]
    );

    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "ping")
        .await
        .unwrap();
    assert_eq!(reply, vec!["alpha-reviewer-s1 echo: ping"]);
}

#[tokio::test]
async fn gateway_cd_overrides_single_template_project() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "default", proj.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    let beta_dir = tempfile::TempDir::new().unwrap();
    gateway.register_project("beta", beta_dir.path());
    gateway.register_bot_template(
        &BotRegistration {
            workflow_slug: "alpha".to_string(),
            role: "lead".to_string(),
            vendor: AgentVendor::Pi,
            persona_id: None,
            im_platform: "mock".to_string(),
            im_chat_id: "chat-1".to_string(),
            chat_handle: None,
            project_dir: None,
            created_at: chrono::Utc::now(),
        },
        proj.path().join("alpha"),
    );

    // /cd to a different project than the bot's: the explicit target wins,
    // so the next message spawns a ROLELESS agent in beta (v0.9.0
    // neutralization — the implicit first-message spawn seeds no role), not
    // the bot. Fake echo format is `{project}-{role}-{sid}`, so an empty
    // role renders as `beta--s1`.
    gateway
        .handle_text("mock", "chat-1", "alice", "/cd beta")
        .await
        .unwrap();
    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "hello")
        .await
        .unwrap();
    assert_eq!(reply, vec!["beta--s1 echo: hello"]);
}

#[tokio::test]
async fn gateway_reconciles_orphan_chat_sessions() {
    use patele_harness::{InProcBackend, MuxSessionSpec};
    use std::path::PathBuf;

    let fake = Arc::new(FakeAdapter::default());
    let proj2 = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj2.path());

    // v0.8.8 F1 — the tracked pane is keyed by sid: s1 = alpha/lead →
    // patele-chat-alpha-s1 (NOT ...-lead). The first /new mints s1.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi lead")
        .await
        .unwrap();

    // Two live patele-chat-* processes injected via a fake ProcessBackend:
    // one matches the tracked session (by sid), the other is an orphan that
    // outlived a prior daemon (dashed slug to exercise the parser).
    let backend = InProcBackend::new();
    let spec = |name: &str| MuxSessionSpec::new(name, vec!["true".into()], PathBuf::from("/tmp"));
    backend
        .spawn(spec(&chat_session_name("alpha", "s1")))
        .await
        .unwrap();
    backend
        .spawn(spec("patele-chat-ghost-proj-zombie"))
        .await
        .unwrap();

    let inventory = gateway.inventory_via_backend(&backend).await.unwrap();
    assert_eq!(inventory.tracked, vec!["patele-chat-alpha-s1".to_string()]);
    assert_eq!(
        inventory.orphans,
        vec![OrphanSession {
            name: "patele-chat-ghost-proj-zombie".to_string(),
            slug: "ghost-proj".to_string(),
            // v0.8.8 F1 — trailing segment is the sid.
            sid: "zombie".to_string(),
        }]
    );

    // The global display entry lists the tracked session and flags the orphan.
    let live = patele_harness::list_chat_sessions(&backend).await.unwrap();
    let rendered = gateway.render_all_sessions(&live);
    assert!(
        rendered.contains("s1:alpha:pi:lead"),
        "rendered: {rendered}"
    );
    // v0.8.8 F1 — the orphan render labels the trailing segment as the sid
    // (a daemon-outliving pane cannot recover a role from the sid-keyed
    // name, so the display shows sid — accepted UX cost).
    assert!(
        rendered.contains("orphan patele-chat-ghost-proj-zombie (slug=ghost-proj sid=zombie)"),
        "rendered: {rendered}"
    );
}

#[tokio::test]
async fn gateway_newproject_validates_args_and_requires_path_context() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    // Missing path → usage error (parsed before any path-context check).
    let usage = gateway
        .handle_text("mock", "chat-1", "alice", "/newproject demo")
        .await;
    assert!(format!("{:#}", usage.unwrap_err()).contains("用法"));
    // Valid args, but project creation is not configured on this gateway.
    let err = gateway
        .handle_text("mock", "chat-1", "alice", "/newproject demo /tmp/demo")
        .await
        .expect_err("expected not-configured error");
    assert!(format!("{err:#}").contains("not configured"));
    assert!(Gateway::is_gateway_command("/newproject demo /x"));
}

/// #239 — `/newproject` on a directory that already is a project never
/// registers a second one: a project the chat can see is switched to; a
/// directory owned by someone else is refused without naming its project.
/// Both outcomes return before anything is written (no trust entry, no
/// `state.json` rewrite), so the seeds go straight into the registry.
#[tokio::test]
async fn gateway_newproject_on_a_registered_directory_reuses_it() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let seed = |slug: &str, dir_name: &str, owner: Option<&str>| {
        let dir = tmp.path().join(dir_name);
        std::fs::create_dir_all(dir.join(".patele")).unwrap();
        let mut state = patele_core::ProjectState::initial(slug.to_string());
        state.owner = owner.map(str::to_string);
        state.save(&PatelePaths::project_state_in(&dir)).unwrap();
        patele_core::config::upsert_project(
            &paths.root,
            patele_core::ProjectEntry {
                slug: slug.to_string(),
                path: dir.clone(),
                host: "local".into(),
                remote_slug: None,
                remote_path: None,
                team: "dev".into(),
                installed_at: chrono::Utc::now(),
            },
        )
        .unwrap();
        dir
    };
    let mine = seed("sdk", "work-a", None);
    let theirs = seed("bobs", "work-b", Some("user:ubob"));
    let state_before = std::fs::read(PatelePaths::project_state_in(&mine)).unwrap();

    let fake = Arc::new(FakeAdapter::default());
    let home = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", home.path());
    gateway.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    gateway.enable_project_creation(paths.clone());

    let reply = gateway
        .handle_text(
            "mock",
            "chat-1",
            "alice",
            &format!("/newproject sdk2 {}/", mine.display()),
        )
        .await
        .unwrap();
    assert!(reply[0].contains("已是项目 sdk"), "{reply:?}");
    assert!(reply[0].contains("project set to sdk"), "{reply:?}");
    let chat = ChatKey::new("mock", "chat-1", "alice");
    assert_eq!(gateway.current_project.get(&chat).as_deref(), Some("sdk"));
    assert_eq!(
        std::fs::read(PatelePaths::project_state_in(&mine)).unwrap(),
        state_before,
        "the existing project's state.json is untouched"
    );

    let err = gateway
        .handle_text(
            "mock",
            "chat-1",
            "alice",
            &format!("/newproject mine {}", theirs.display()),
        )
        .await
        .expect_err("another owner's directory is refused");
    let err = format!("{err:#}");
    assert!(err.contains("已被其他项目使用"), "{err}");
    assert!(!err.contains("bobs"), "names nothing: {err}");

    let slugs: Vec<String> = patele_core::config::load(&paths.root)
        .unwrap()
        .projects
        .into_iter()
        .map(|p| p.slug)
        .collect();
    assert_eq!(slugs, ["sdk", "bobs"]);
}

#[test]
fn expand_project_path_requires_absolute_and_expands_tilde() {
    assert_eq!(
        expand_project_path("/srv/code/app").unwrap(),
        std::path::PathBuf::from("/srv/code/app")
    );
    assert!(expand_project_path("relative/dir").is_err());
    let home = expand_project_path("~/code/app").unwrap();
    assert!(home.is_absolute());
    assert!(home.ends_with("code/app"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_sessions_isolated_across_frontends_own_only() {
    // v0.8.18 柱2 档0 — own-only across frontends: a web chat (and another
    // IM chat) does NOT see or address a session a DIFFERENT chat created.
    // The pre-0.8.18 "web is a global operator view" + cross-frontend-by-
    // project sharing are gone; both return for ONE user via 档1 (a shared
    // identity linking the web token to the chat_id).
    let fake = Arc::new(FakeAdapter::default());
    // v0.8.22 P0-3/P0-4 — isolated tempdir (see
    // `gateway_sessions_shows_model_and_context` for why the shared
    // "/tmp/alpha" literal is unsafe now that `/sessions` also reads
    // on-disk history).
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    let mut events = gateway.subscribe_events();

    // A Telegram chat creates a session.
    gateway
        .handle_text("telegram", "tg-1", "rob", "/new pi assistant")
        .await
        .unwrap();

    // The web console no longer sees a session it didn't create (own-only).
    let listing = gateway
        .handle_text("web", "web-api", "web-api", "/sessions")
        .await
        .unwrap();
    assert_eq!(
        listing,
        vec!["no sessions"],
        "web should NOT see the IM-created session under own-only: {listing:?}"
    );

    // …and cannot /use it (refused as unknown — no existence leak).
    let used = gateway
        .handle_text("web", "web-chat", "web-user", "/use s1")
        .await
        .unwrap();
    assert_eq!(used, vec!["unknown session for this chat: s1"]);

    // A different Telegram chat in the same default project also does NOT
    // see it (the same-project sharing leak is gone). On Telegram the list
    // rides the event sink (text + switch buttons).
    let other = list_text(
        &mut gateway,
        &mut events,
        "telegram",
        "tg-2",
        "bob",
        "/sessions",
    )
    .await;
    assert_eq!(other, vec!["📁 当前项目: alpha\n暂无会话 —— /new 开一个"]);

    // The OWNER (tg-1) still sees AND addresses its own session — isolation
    // doesn't break the owner's own flow.
    let owner_sees = list_text(
        &mut gateway,
        &mut events,
        "telegram",
        "tg-1",
        "rob",
        "/sessions",
    )
    .await;
    assert!(
        owner_sees.iter().any(|r| r.contains("s1 pi")),
        "owner should see its own session: {owner_sees:?}"
    );
    let owner_uses = gateway
        .handle_text("telegram", "tg-1", "rob", "/use s1")
        .await
        .unwrap();
    assert_eq!(owner_uses, vec!["using session s1\n↓ 查看状态 → /status"]);
}

#[tokio::test]
async fn two_same_role_sessions_get_distinct_sids() {
    // v0.8.8 F1 — the (project, role) dedup is GONE: every `/new` mints a
    // fresh sid, so two `/new pi assistant` calls yield s1 + s2 (two
    // independent panes / pumps), NOT a reused s1. This is the keystone
    // behavior change — a chat can now run multiple same-role sessions
    // side by side. (The spawn-storm guard is ensure_current_session's
    // contains_key early-return for PLAIN messages, not this dedup — see
    // plain_messages_reuse_current_session_no_storm.)
    let fake = Arc::new(FakeAdapter::default());
    // v0.8.22 P0-3/P0-4 — isolated tempdir: the count-based assertion
    // below (`starts_with('s')`) would over-count if a "最近结束" history
    // row leaked in from another test sharing the literal "/tmp/alpha".
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());

    let first = gateway
        .handle_text("mock", "chat-1", "alice", "/new pi assistant")
        .await
        .unwrap();
    assert_eq!(first, vec!["created session s1\n↓ 查看状态 → /status"]);
    // Same project + role → a SECOND, distinct session s2 (no reuse).
    let again = gateway
        .handle_text("mock", "chat-1", "alice", "/new pi assistant")
        .await
        .unwrap();
    assert_eq!(
        again,
        vec!["created session s2\n↓ 查看状态 → /status"],
        "F1: a repeat /new of the same role must mint a NEW sid, not reuse s1"
    );
    // A third /new (different role) → s3.
    let other_role = gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    assert_eq!(other_role, vec!["created session s3\n↓ 查看状态 → /status"]);

    // Three sessions tracked — two same-role (s1, s2) + one (s3).
    let listing = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(
        listing[0].lines().skip(1).count(),
        3,
        "expected 3 distinct sessions (no dedup): {}",
        listing[0]
    );
}

/// W1 `/role` — switch the chat's CURRENT session to a fresh `--agent
/// <role>` while keeping the SAME gateway session id, so a follow-up turn
/// routes to the new role and `/use <sid>` still resolves. Also covers the
/// no-active-session error path and that `/help` advertises `/role`.
/// Sink-less (sync reply path), matching the other `*_echoes` tests.
#[tokio::test]
async fn gateway_role_switches_current_session_in_place() {
    let fake = Arc::new(FakeAdapter::default());
    // `/role` validates `.claude/agents/<role>.md` under the project dir
    // before re-spawning, so point the project at a real temp dir and seed
    // the target role there. v0.8.7 (FIX-2): the create path now validates
    // too, so the default `cto` (spawned by `/new`) must also be seeded.
    let tmp = tempfile::tempdir().unwrap();
    seed_role(tmp.path(), "cto");
    seed_role(tmp.path(), "reviewer");
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    // No active session yet → `/role` returns the helpful Chinese error.
    let no_session = gateway
        .handle_text("mock", "chat-1", "alice", "/role reviewer")
        .await
        .expect_err("/role with no active session should error");
    assert!(
        format!("{no_session:#}").contains("活动会话"),
        "expected the no-active-session hint: {no_session:#}"
    );

    // Start a default `cto` session (s1) and confirm the role binding.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    let cto_reply = gateway
        .handle_text("mock", "chat-1", "alice", "hi")
        .await
        .unwrap();
    assert_eq!(cto_reply, vec!["alpha-cto-s1 echo: hi"]);

    // /role flips s1 to `reviewer` in place — same sid, fresh agent.
    let switched = gateway
        .handle_text("mock", "chat-1", "alice", "/role reviewer")
        .await
        .unwrap();
    assert_eq!(
        switched,
        vec!["switched session s1 to role reviewer\n↓ 查看状态 → /status"]
    );

    // A follow-up turn now routes to the reviewer pane under the SAME sid.
    let after = gateway
        .handle_text("mock", "chat-1", "alice", "still here?")
        .await
        .unwrap();
    assert_eq!(after, vec!["alpha-reviewer-s1 echo: still here?"]);

    // The session list shows the new role bound to the same sid (no s2).
    // (The auto-title from "hi" is sid-scoped and survives the `/role`
    // re-spawn, but now rides the switch button, not this text row.)
    let listing = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(listing, vec!["📁 当前项目: alpha\ns1 pi"]);

    // `/use s1` still resolves the same (now-reviewer) session.
    let used = gateway
        .handle_text("mock", "chat-1", "alice", "/use s1")
        .await
        .unwrap();
    assert_eq!(used, vec!["using session s1\n↓ 查看状态 → /status"]);

    // /help is a short, grouped list that still names the everyday
    // commands — and no `<a|b>` hint, which chat would turn into a link.
    let help = render_help();
    for cmd in ["/new", "/use", "/status", "/role", "/cd", "/interrupt"] {
        assert!(help.contains(cmd), "help names {cmd}: {help}");
    }
    assert!(help.lines().count() <= 8, "help stays short: {help}");
    assert!(!help.contains("<id|"), "{help}");
}

/// V0.8.6 fix #5 — `/role` to a missing role must NOT destroy the live
/// session: it validates `.claude/agents/<role>.md` (under the session's
/// project dir) before any teardown, so a typo / absent role is rejected
/// with a clear hint and the working pane stays intact (same sid + role,
/// no re-spawn). A switch to a role that DOES exist still works.
#[tokio::test]
async fn gateway_role_missing_role_keeps_session_intact() {
    let fake = Arc::new(FakeAdapter::default());
    let tmp = tempfile::tempdir().unwrap();
    // `cto` (the `/new` default) + `reviewer` exist; `ghost` deliberately
    // does not. v0.8.7 (FIX-2): the create path validates the persona, so
    // the default `cto` must be seeded for `/new` to succeed.
    seed_role(tmp.path(), "cto");
    seed_role(tmp.path(), "reviewer");
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    // Start a default `cto` session (s1) and drive it once so the pane is
    // demonstrably live.
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    let cto_reply = gateway
        .handle_text("mock", "chat-1", "alice", "hi")
        .await
        .unwrap();
    assert_eq!(cto_reply, vec!["alpha-cto-s1 echo: hi"]);
    // One spawn so far (the `cto` start); the bad switch must not add another.
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    // `/role ghost` → Err with the missing-role hint; session UNCHANGED.
    let err = gateway
        .handle_text("mock", "chat-1", "alice", "/role ghost")
        .await
        .expect_err("/role to a missing role should error");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("role 不存在") && msg.contains("ghost.md"),
        "expected the missing-role hint naming the file: {msg}"
    );
    // No teardown + re-spawn happened on the bad role.
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        1,
        "a bad /role must not re-spawn (no teardown of the live pane)"
    );

    // The session is still resolvable, still s1, still `cto`. (The title
    // auto-set from "hi" now rides the switch button, not this text row.)
    let listing = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(listing, vec!["📁 当前项目: alpha\ns1 pi"]);
    // And a follow-up turn still routes to the SAME live `cto` pane.
    let still_cto = gateway
        .handle_text("mock", "chat-1", "alice", "still here?")
        .await
        .unwrap();
    assert_eq!(still_cto, vec!["alpha-cto-s1 echo: still here?"]);

    // A switch to a role that DOES exist still works (same sid, fresh agent).
    let switched = gateway
        .handle_text("mock", "chat-1", "alice", "/role reviewer")
        .await
        .unwrap();
    assert_eq!(
        switched,
        vec!["switched session s1 to role reviewer\n↓ 查看状态 → /status"]
    );
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "a valid /role re-spawns exactly once"
    );
    let after = gateway
        .handle_text("mock", "chat-1", "alice", "now?")
        .await
        .unwrap();
    assert_eq!(after, vec!["alpha-reviewer-s1 echo: now?"]);
}

// ===== v0.8.22 P1 — session-title system: `/rename` =====

/// `/rename` with no active session gives the usage/context error (not a
/// system-fault message) — mirrors `/role`'s no-active-session path.
#[tokio::test]
async fn gateway_rename_with_no_active_session_errors() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", proj.path());

    let err = gateway
        .handle_text("mock", "chat-1", "alice", "/rename hello")
        .await
        .expect_err("/rename with no active session should error");
    assert!(
        format!("{err:#}").contains("活动会话"),
        "expected the no-active-session hint: {err:#}"
    );
}

/// `/rename` with a blank title is rejected with a usage hint (never a
/// silent no-op or a system-fault message).
#[tokio::test]
async fn gateway_rename_blank_title_is_rejected() {
    let fake = Arc::new(FakeAdapter::default());
    let tmp = tempfile::tempdir().unwrap();
    seed_role(tmp.path(), "cto");
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();

    let err = gateway
        .handle_text("mock", "chat-1", "alice", "/rename    ")
        .await
        .expect_err("/rename with a blank title should error");
    assert!(
        format!("{err:#}").contains("用法"),
        "expected the usage hint: {err:#}"
    );
}

/// `/rename` on the current session sets its title (rule-based, no LLM —
/// verified by the input surviving verbatim short and getting collapsed
/// when it has extra whitespace), and the title is STICKY: a later plain
/// message must NOT overwrite it via the first-message auto-title path
/// (the precedence `apply_title` enforces).
#[tokio::test]
async fn gateway_rename_sets_sticky_title_surfaced_in_sessions() {
    let fake = Arc::new(FakeAdapter::default());
    let tmp = tempfile::tempdir().unwrap();
    seed_role(tmp.path(), "cto");
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();

    let renamed = gateway
        .handle_text("mock", "chat-1", "alice", "/rename  my   custom title  ")
        .await
        .unwrap();
    // The receipt names the session, the new title, and — always — what
    // the vendor did with it (this fake vendor has no title surface, so
    // the honest answer is "patele-side only").
    assert_eq!(
        renamed,
        vec![
            "已重命名 s1 →「my custom title」\n· 仅 patele 侧(pi 无会话标题接口)\
             \n↓ 本项目会话 → /sessions"
        ]
    );

    // The title moved off the /sessions text row onto the switch button.
    let listing = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(listing, vec!["📁 当前项目: alpha\ns1 pi"]);
    // …and the rename SURFACES on the picker button.
    let chat = ChatKey::new("mock", "chat-1", "alice");
    let s1_button = |g: &Gateway| {
        g.session_switch_options(&chat, false)
            .into_iter()
            .find(|o| o.id == "s1")
            .map(|o| o.label.trim_end_matches('\u{2800}').to_string())
    };
    assert_eq!(
        s1_button(&gateway).as_deref(),
        Some("✓ s1 pi (my custom title)")
    );

    // A later plain message must NOT clobber the rename via auto-title.
    gateway
        .handle_text("mock", "chat-1", "alice", "totally different first message")
        .await
        .unwrap();
    let listing2 = gateway
        .handle_text("mock", "chat-1", "alice", "/sessions")
        .await
        .unwrap();
    assert_eq!(listing2, vec!["📁 当前项目: alpha\ns1 pi"]);
    assert_eq!(
        s1_button(&gateway).as_deref(),
        Some("✓ s1 pi (my custom title)"),
        "an explicit /rename must survive a later message (sticky user title)"
    );
}

/// `[<sid>] <title>` parsing: a leading `s<N>` is a TARGET only when a
/// title follows it, so `/rename s3` still titles the CURRENT session
/// "s3" instead of silently renaming a different session to nothing.
#[test]
fn rename_arg_splits_a_leading_sid_only_when_a_title_follows() {
    assert_eq!(
        split_leading_sid("s12 release checklist"),
        Some(("s12", "release checklist"))
    );
    // Extra whitespace around the title is the caller's to trim.
    assert_eq!(
        split_leading_sid("s3   spaced  out "),
        Some(("s3", "spaced  out"))
    );
    // No remainder ⇒ the whole thing is a title for the current session.
    assert_eq!(split_leading_sid("s3"), None);
    assert_eq!(split_leading_sid("s3   "), None);
    // Not a sid shape ⇒ plain title, even when it starts with `s`.
    assert_eq!(split_leading_sid("session cleanup"), None);
    assert_eq!(split_leading_sid("s12a bad shape"), None);
    assert_eq!(split_leading_sid("ship the rename"), None);
}

/// `/rename <sid> <title>` renames a session that is NOT the current one —
/// the same leading-id convention `/stop` / `/use` / `/interrupt` take —
/// and the receipt names the session actually renamed (so a mis-parse is
/// visible immediately rather than silently retitling the current chat).
#[tokio::test]
async fn gateway_rename_targets_an_explicit_sid() {
    let fake = Arc::new(FakeAdapter::default());
    let tmp = tempfile::tempdir().unwrap();
    seed_role(tmp.path(), "cto");
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    // s2 is current; rename s1 by id.
    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "/rename s1 the older one")
        .await
        .unwrap();
    assert!(
        reply[0].starts_with("已重命名 s1 →「the older one」"),
        "receipt must name the targeted sid: {:?}",
        reply
    );
    let s1 = read_session_meta(tmp.path(), "s1").unwrap();
    let s2 = read_session_meta(tmp.path(), "s2").unwrap();
    assert_eq!(s1.title.as_deref(), Some("the older one"));
    assert_eq!(s1.title_source, Some(TitleSource::User));
    assert!(s2.title.is_none(), "the current session must be untouched");
}

/// A sid another chat owns is not renameable — and reads exactly like an
/// unknown one (no existence disclosure), matching `/stop`'s answer.
#[tokio::test]
async fn gateway_rename_refuses_a_foreign_sid() {
    let fake = Arc::new(FakeAdapter::default());
    let tmp = tempfile::tempdir().unwrap();
    seed_role(tmp.path(), "cto");
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    gateway
        .handle_text("mock", "chat-2", "bob", "/new pi cto")
        .await
        .unwrap();

    let reply = gateway
        .handle_text("mock", "chat-2", "bob", "/rename s1 not mine")
        .await
        .unwrap();
    assert!(
        reply[0].starts_with("unknown session for this chat: s1"),
        "{:?}",
        reply
    );
    let unknown = gateway
        .handle_text("mock", "chat-2", "bob", "/rename s99 nope")
        .await
        .unwrap();
    assert!(
        unknown[0].starts_with("unknown session for this chat: s99"),
        "a foreign sid and an unknown sid must read identically: {:?}",
        unknown
    );
    assert!(read_session_meta(tmp.path(), "s1").unwrap().title.is_none());
}

/// A STOPPED session is renameable: `meta.json` outlives the live map, and
/// the web rail offers rename on history rows. The vendor push still runs,
/// with NO live thread — which is exactly what tells a vendor whose title
/// surface is an RPC (legacy harness) to answer `Deferred`.
#[tokio::test]
async fn gateway_rename_works_on_a_stopped_session() {
    let fake = Arc::new(FakeAdapter::default());
    let tmp = tempfile::tempdir().unwrap();
    seed_role(tmp.path(), "cto");
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    gateway.stop_session_detached("s1").await.unwrap();
    assert!(!gateway.is_session_live("s1"));

    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "/rename s1 archived work")
        .await
        .unwrap();
    assert!(
        reply[0].starts_with("已重命名 s1 →「archived work」"),
        "a stopped session must rename like a live one: {:?}",
        reply
    );
    let meta = read_session_meta(tmp.path(), "s1").unwrap();
    assert_eq!(meta.title.as_deref(), Some("archived work"));
    let pushes = fake.title_pushes.lock().await.clone();
    assert_eq!(
        pushes,
        vec![("s1".to_string(), "archived work".to_string(), false)],
        "the vendor push must run with no live thread"
    );
}

/// The rename reaches the VENDOR's own title surface, and the receipt says
/// so — the whole point of wiring it through the adapter rather than only
/// writing patele's meta.json.
#[tokio::test]
async fn gateway_rename_pushes_the_title_to_the_vendor() {
    let fake = Arc::new(FakeAdapter::default().with_title_surface());
    let tmp = tempfile::tempdir().unwrap();
    seed_role(tmp.path(), "cto");
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();

    let reply = gateway
        .handle_text("mock", "chat-1", "alice", "/rename ship it")
        .await
        .unwrap();
    assert!(
        reply[0].contains("已同步到 pi 自己的会话标题"),
        "a real push must be reported as synced: {:?}",
        reply
    );
    let pushes = fake.title_pushes.lock().await.clone();
    assert_eq!(
        pushes,
        vec![("s1".to_string(), "ship it".to_string(), true)],
        "the live session's push carries its thread handle"
    );

    // Renaming again shows what it replaced.
    let again = gateway
        .handle_text("mock", "chat-1", "alice", "/rename ship it twice")
        .await
        .unwrap();
    assert!(
        again[0].starts_with("已重命名 s1 「ship it」→「ship it twice」"),
        "the receipt must show the previous title: {:?}",
        again
    );
}

// ===== v0.8.5 D6 — AskUserQuestion → IM round-trip (External origin) =====

/// Build a 3-option single-select prompt with distinct real ids vs labels,
/// so the idx→id reverse mapping is actually exercised (a click on index 1
/// must resolve to id `m-sonnet`, not the label or the index).
fn ask_prompt(token: &str) -> ChoicePrompt {
    ChoicePrompt {
        token: token.to_string(),
        title: "Which model?".to_string(),
        options: vec![
            ChoiceOption {
                id: "m-opus".into(),
                label: "Opus".into(),
            },
            ChoiceOption {
                id: "m-sonnet".into(),
                label: "Sonnet".into(),
            },
            ChoiceOption {
                id: "m-haiku".into(),
                label: "Haiku".into(),
            },
        ],
        multi: false,
    }
}

/// §8-8 D6 e2e (no live socket): the mcp.sock handler registers an
/// External-origin pending in the SHARED registry; an inbound option click
/// delivered through the gateway resolves it token-globally and the waiting
/// oneshot receives the resolved `ChoiceSelection` with the correct REAL
/// option id (idx 1 → `m-sonnet`). This is exactly the D6 ingress contract
/// minus the UnixStream transport.
#[tokio::test]
async fn d6_external_origin_inbound_click_resolves_oneshot() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());

    // The shared registry the daemon hands to BOTH the gateway and the
    // mcp.sock handler. Here the test plays the handler: register the
    // External pending under the token (mcp.sock keys by token; the
    // gateway resolves token-globally).
    let shared = Arc::new(Mutex::new(crate::pending::PendingInteractions::new()));
    gateway.set_pending(shared.clone());

    let token = "habc123";
    let (tx, rx) = tokio::sync::oneshot::channel::<ChoiceSelection>();
    shared.lock().await.register(
        token.to_string(),
        ask_prompt(token),
        InteractionOrigin::External { reply: tx },
        Instant::now() + std::time::Duration::from_secs(600),
    );

    // The user clicks option index 1 ("Sonnet"). Delivered as a callback
    // selection, never as text — note there is NO current gateway session
    // for this chat, proving resolution is purely token-based.
    let replies = gateway
        .handle_message(
            "telegram",
            "chat-9",
            "bob",
            None,
            "",
            "",
            &[],
            Some(&ChoiceReply {
                data: format!("{token}:1"),
            }),
        )
        .await
        .unwrap();
    // External delivery produces no chat reply (the answer flows over the
    // oneshot back to the blocked hook, not back to the chat).
    assert!(
        replies.is_empty(),
        "External resolve must not emit a chat reply: {replies:?}"
    );

    // The blocked hook task receives the resolved selection with the REAL
    // id mapped from the positional index — not the label, not the index.
    let got = rx.await.expect("oneshot delivered");
    assert_eq!(got.token, token);
    assert_eq!(got.ids, vec!["m-sonnet".to_string()]);
    assert_eq!(got.free_text, None);

    // Single-flight: the pending was removed on resolve.
    assert!(
        shared.lock().await.is_empty(),
        "pending consumed on resolve"
    );
}

/// A click whose token matches no live pending (expired / already-answered)
/// must not panic and must leave the registry untouched; the user sees a
/// benign "expired" notice. Mirrors the daemon timeout path where the
/// handler `take_by_token`s a now-absent entry.
#[tokio::test]
async fn d6_external_stale_token_click_is_benign() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    let shared = Arc::new(Mutex::new(crate::pending::PendingInteractions::new()));
    gateway.set_pending(shared.clone());

    // No registration — simulate a click after the pending already lapsed.
    let replies = gateway
        .handle_message(
            "telegram",
            "chat-9",
            "bob",
            None,
            "",
            "",
            &[],
            Some(&ChoiceReply {
                data: "hdead:0".to_string(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(replies, vec!["this choice has expired".to_string()]);
    assert!(shared.lock().await.is_empty());
}

/// Timeout/drain: an External pending that lapses is returned by
/// `drain_expired` (so the daemon can forget it) and, once dropped, the
/// blocked hook's oneshot receiver observes a `RecvError` — which the
/// daemon maps to the `{"timeout":true}` response. Exercised at the
/// registry layer (the gateway holds the same `Arc`).
#[tokio::test]
async fn d6_external_pending_timeout_drops_oneshot() {
    let shared = Arc::new(Mutex::new(crate::pending::PendingInteractions::new()));
    let (tx, rx) = tokio::sync::oneshot::channel::<ChoiceSelection>();
    let token = "hstale1";
    // Register already-expired (expires_at in the past).
    shared.lock().await.register(
        token.to_string(),
        ask_prompt(token),
        InteractionOrigin::External { reply: tx },
        Instant::now() - std::time::Duration::from_secs(1),
    );
    let drained = shared.lock().await.drain_expired(Instant::now());
    assert_eq!(drained.len(), 1, "lapsed External pending is drained");
    // Dropping the drained pending drops its sender; the blocked hook's
    // receiver then errors (daemon → {"timeout":true}).
    drop(drained);
    assert!(rx.await.is_err(), "dropped sender ⇒ receiver RecvError");
    assert!(shared.lock().await.is_empty());
}

/// (v0.8.5 S2) A click on a prompt past its TTL must be treated as absent.
/// `resolve_selection` drains lapsed entries first, so `take_by_token`
/// finds nothing and the user sees the benign "expired" notice — the
/// lapsed Directive is NOT re-entered into dispatch. Without the drain the
/// stale prompt would resolve and re-run the directive long after the TTL.
#[tokio::test]
async fn expired_pending_is_drained_before_resolve() {
    let fake = Arc::new(FakeAdapter::default());
    let proj = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake, "alpha", proj.path());
    let shared = Arc::new(Mutex::new(crate::pending::PendingInteractions::new()));
    gateway.set_pending(shared.clone());

    let token = "texpired";
    // A Directive-origin prompt registered already past its TTL.
    shared.lock().await.register(
        "telegram:chat-1:bob::sess".to_string(),
        ask_prompt(token),
        InteractionOrigin::Directive {
            session_id: "sess".to_string(),
            directive: Directive {
                name: "model".into(),
                args: String::new(),
                choice: None,
            },
        },
        Instant::now() - std::time::Duration::from_secs(1),
    );

    let replies = gateway
        .handle_message(
            "telegram",
            "chat-1",
            "bob",
            None,
            "",
            "",
            &[],
            Some(&ChoiceReply {
                data: format!("{token}:0"),
            }),
        )
        .await
        .unwrap();
    assert_eq!(replies, vec!["this choice has expired".to_string()]);
    assert!(
        shared.lock().await.is_empty(),
        "lapsed pending drained, not resolved"
    );
}

// ========================================================================
// v0.9.0 W2 (F2/F5/F7) — delegation semantics, guardrails, reliability.
// ========================================================================

/// Build a delegation-wired gateway behind an `Arc<Mutex>`: event sink
/// (drained) + delegation notifier tx + the notifier task. Mirrors the
/// daemon startup order (delegation_tx BEFORE set_event_sink so pumps
/// capture it). Returns the shared handle.
async fn delegation_gateway_with_factory(
    project_dir: &std::path::Path,
    factory: crate::daemon::AdapterFactory,
) -> Arc<tokio::sync::Mutex<Gateway>> {
    delegation_gateway_with_setup(project_dir, factory, None).await
}

/// The delegation fixture, optionally with a `PatelePaths` so the pump has
/// a progress journal to write to (a test that reads the activity a parent
/// would see needs one; the signal-level tests do not).
async fn delegation_gateway_with_setup(
    project_dir: &std::path::Path,
    factory: crate::daemon::AdapterFactory,
    paths: Option<patele_core::PatelePaths>,
) -> Arc<tokio::sync::Mutex<Gateway>> {
    let mut gw = Gateway::new_with_factory(factory, "alpha", project_dir);
    gw.register_project("alpha", project_dir);
    if let Some(paths) = paths {
        gw.enable_project_creation(paths);
    }
    let (dtx, drx) = tokio::sync::mpsc::unbounded_channel();
    gw.set_delegation_notifier_tx(dtx);
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(etx);
    tokio::spawn(async move { while erx.recv().await.is_some() {} });
    let gateway = Arc::new(tokio::sync::Mutex::new(gw));
    // Production runs reconciliation before draining live signals. Finish
    // that empty-project startup phase before returning the fixture too,
    // so a newly-created watch cannot race a historical replay.
    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    let notifier_gateway = Arc::clone(&gateway);
    tokio::spawn(Gateway::run_delegation_notifier(notifier_gateway, drx));
    gateway
}

async fn delegation_gateway(project_dir: &std::path::Path) -> Arc<tokio::sync::Mutex<Gateway>> {
    // A FRESH fake per spawn so each session's pump has its OWN event
    // queue when two sessions (parent + child) run concurrently. Wakeups
    // are already per-identity (`FakeAdapter::events_notify`).
    let factory: crate::daemon::AdapterFactory = Arc::new(|vendor, _protocol| {
        // `with_turn_boundary` mirrors every current adapter (all emit
        // `TurnCompleted`) — required since v0.9.5: the delegation
        // notification fires on the turn boundary, not per answer.
        Arc::new(FakeAdapter::new(vendor).with_turn_boundary())
            as Arc<dyn HarnessAdapter + Send + Sync>
    });
    delegation_gateway_with_factory(project_dir, factory).await
}

/// e2e: an Ambient spawn records the parent lineage + trigger + title; a
/// notifying dispatch wakes the parent with a minimal completion turn; the child's
/// turn is durably on disk by the time the notification lands (ordering).
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_e2e_spawn_dispatch_notifies_parent_and_ordering() {
    use patele_harness::execution::turns_mirror::read_all_turns;
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let paths = PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    gateway.lock().await.enable_project_creation(paths.clone());

    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = {
        let mut gw = gateway.lock().await;
        gw.create_delegated_session(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: parent_sid.clone(),
                depth: 0,
                role: String::new(),
            }),
            Some("research task".into()),
        )
        .await
        .unwrap()
        .sid
    };
    // Child meta records the delegation lineage + spawn trigger + title.
    let cmeta = read_session_meta(&project_dir, &child_sid).unwrap();
    assert_eq!(cmeta.parent_sid.as_deref(), Some(parent_sid.as_str()));
    assert_eq!(cmeta.delegation_depth, 1);
    assert_eq!(cmeta.trigger.as_deref(), Some("session_spawn"));
    assert_eq!(cmeta.title.as_deref(), Some("research task"));

    // Dispatch (arm the watch + drive the child's turn).
    {
        let mut gw = gateway.lock().await;
        gw.dispatch_for_test(
            &child_sid,
            &parent_sid,
            patele_harness::NotifyMode::Final,
            Some("research task".into()),
            "do the research",
        )
        .await;
    }

    // The notifier delivers a completion turn to the parent (poll off-lock).
    let mut notified = false;
    for _ in 0..200 {
        let turns = read_all_turns(&project_dir, &parent_sid).unwrap_or_default();
        if turns
            .iter()
            .any(|turn| turn.user.starts_with(&format!("{child_sid} done · ")))
        {
            notified = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(notified, "parent must receive the completion notification");
    let progress =
        patele_core::progress::read_all_events(&paths.progress_jsonl("alpha")).unwrap_or_default();
    assert!(
        progress.iter().any(|event| {
            event.get("event").and_then(serde_json::Value::as_str)
                == Some(patele_harness::execution::progress_bridge::DELEGATION_COMPLETED)
                && event.get("child_sid").and_then(serde_json::Value::as_str)
                    == Some(child_sid.as_str())
        }),
        "delegation_completed must be durably appended before the parent notification is observable: {progress:#?}"
    );
    // ORDERING: the child's turn is durably on disk (collect sees it).
    let child_turns = read_all_turns(&project_dir, &child_sid).unwrap_or_default();
    assert!(
        child_turns
            .iter()
            .any(|t| t.assistant.contains("echo: do the research")),
        "child turn is durably appended BEFORE the notification (read-your-writes)"
    );
}

/// issue #195 — a parent BLOCKING on a child (`agent{wait}` /
/// `agent_read{sid,wait}`) is about to hold the answer, so the notifier
/// must hand this boundary over rather than push the same report a second
/// time. Measured before the fix: the notifier delivered 1 ms after the
/// boundary while the waiter's post-hoc disarm was still reading files, and
/// the parent paid a whole extra turn to answer "I already reported that".
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn an_inline_waiter_takes_the_completion_and_the_notifier_stands_down() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;

    let waited_on;
    {
        let mut gw = gateway.lock().await;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                None,
                patele_harness::TurnRouting::Queue,
                None,
            )
            .expect("the child accepts a request");
        // The claim goes in BEFORE the task is submitted — the whole point
        // is that it cannot lose a race with the boundary.
        assert!(gw.claim_request_wait(&child, &request_id, 60));
        let receipt = gw
            .submit_to_sid(&child, "do the work".into())
            .await
            .unwrap();
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &request_id,
            &receipt,
        );
        waited_on = request_id;
    }

    // Wait until the notifier has PROCESSED the boundary — it resolves the
    // request either way, so a resolved request is the non-destructive
    // proof that the delivery decision has already been made.
    let mut delivered = false;
    for _ in 0..400 {
        if gateway
            .lock()
            .await
            .delegation_request_state(&child, &waited_on)
            .is_none_or(|state| state.is_terminal())
        {
            delivered = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(delivered, "the notifier must consume the boundary");
    assert!(
        patele_notification_turns(&project_dir, &parent).is_empty(),
        "the parent already holds this answer; a notification turn is a second copy"
    );
    // …and the waiter is told the completion is its to report, which is
    // what saves a wait that lapsed in the same instant as the boundary.
    assert!(
        gateway
            .lock()
            .await
            .release_request_wait(&child, &waited_on),
        "a suppressed boundary belongs to the waiter that claimed it"
    );
}

/// The mirror image, and the reason the claim is released rather than
/// simply cleared: a wait that lapsed before the child finished is owed its
/// notification, and the at-least-once contract does not bend for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_lapsed_inline_claim_lets_the_notification_through() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;

    {
        let mut gw = gateway.lock().await;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                None,
                patele_harness::TurnRouting::Queue,
                None,
            )
            .expect("the child accepts a request");
        assert!(gw.claim_request_wait(&child, &request_id, 60));
        // The waiter gives up before the child ever answers.
        assert!(
            !gw.release_request_wait(&child, &request_id),
            "nothing was suppressed yet, so the waiter reports pending"
        );
        let receipt = gw
            .submit_to_sid(&child, "do the work".into())
            .await
            .unwrap();
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &request_id,
            &receipt,
        );
    }

    let mut notified = false;
    for _ in 0..400 {
        if !patele_notification_turns(&project_dir, &parent).is_empty() {
            notified = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        notified,
        "a released claim owes the parent its completion notification"
    );
}

/// A parent and an unrelated child session in the same project.
async fn delegation_pair(gateway: &Arc<tokio::sync::Mutex<Gateway>>) -> (String, String) {
    let mut gw = gateway.lock().await;
    let parent = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let child = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    (parent, child)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn thirteen_collected_completions_are_still_notified_independently() {
    use patele_harness::execution::progress_bridge::{DELEGATION_COLLECTED, DELEGATION_NOTIFIED};
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = PatelePaths {
        root: tmp.path().join("engine"),
        projects_root: tmp.path().join("projects"),
    };
    let gateway = delegation_gateway(tmp.path()).await;
    gateway.lock().await.enable_project_creation(paths.clone());
    let (parent, child) = delegation_pair(&gateway).await;
    let mut requests = Vec::new();
    for n in 0..13 {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some(format!("task {n}")),
                TurnRouting::Queue,
                None,
            )
            .unwrap();
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &id,
            "answer-exec",
        );
        let emitter = gw.delegation_progress_emitter();
        drop(gw);
        // Collected is only a ledger observation, never a delivery ack.
        emitter
            .emit(DelegationProgressRecord {
                slug: "alpha".into(),
                event: DELEGATION_COLLECTED.into(),
                parent_sid: parent.clone(),
                child_sid: child.clone(),
                vendor: AgentVendor::Pi,
                host: "local".into(),
                turn: Some(format!("{child}-1")),
                title: Some(format!("task {n}")),
                reason: None,
            })
            .await;
        requests.push(id);
    }
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        crate::delegation::DelegationSignal {
            child_sid: child.clone(),
            turn_id: format!("{child}-1"),
            exec_turn_id: Some("answer-exec".into()),
            tail: "the answer".into(),
            vendor: AgentVendor::Pi,
            host: "local".into(),
            boundary: true,
            vendor_error: false,
            interim_notes: 0,
            covered_turns: vec![format!("{child}-1")],
            context_pct: None,
            turn: 1,
            error_kind: None,
            conclusion: None,
            continuation: patele_harness::TurnContinuation::Settled,
        },
    )
    .await;
    let store = patele_harness::read_delegation_requests(tmp.path(), &child).unwrap();
    for id in &requests {
        let request = store.get(id).unwrap();
        assert!(request.notified, "{request:?}");
        assert_eq!(
            request.answered_turn.as_deref(),
            Some(format!("{child}-1").as_str())
        );
    }
    let events = patele_core::progress::read_all_events(&paths.progress_jsonl("alpha")).unwrap();
    let notified: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == DELEGATION_NOTIFIED)
        .collect();
    assert_eq!(notified.len(), 13, "{notified:?}");
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == DELEGATION_COLLECTED)
            .count(),
        13
    );
}

#[test]
fn internal_origins_leave_no_rows_behind() {
    let chat = ChatKey::new("telegram", "c1", "u1");
    let mut origins = TurnOrigins::default();
    origins.record(
        "human".into(),
        TurnOrigin::User,
        TurnDisposition::Started,
        chat.clone(),
    );
    for n in 0..13 {
        origins.record(
            format!("note-{n}"),
            TurnOrigin::Internal,
            TurnDisposition::Queued,
            chat.clone(),
        );
    }
    assert_eq!(origins.by_turn.len(), 1);
    assert_eq!(
        origins.take(None),
        TurnOrigin::Internal,
        "an id-less failure cannot claim the only user row while internal work is pending"
    );
    assert_eq!(
        origins.by_turn.len(),
        1,
        "unknown failures consume no identity"
    );
    assert_eq!(origins.take(Some("note-0")), TurnOrigin::Internal);
    assert_eq!(origins.take(Some("human")), TurnOrigin::User);
    // An internal line that joins a human's running turn is not that
    // turn's question: the human's claim on its answer stands (#242).
    origins.record(
        "steer".into(),
        TurnOrigin::User,
        TurnDisposition::Started,
        chat.clone(),
    );
    origins.record(
        "steer".into(),
        TurnOrigin::Internal,
        TurnDisposition::Injected,
        chat,
    );
    assert_eq!(origins.take(Some("steer")), TurnOrigin::User);
    assert!(origins.by_turn.is_empty());
}

/// #242 — a line parked behind a running turn re-addresses the session
/// when ITS turn opens, never when it is accepted; lines parked behind it
/// wait for their own turns.
#[test]
fn a_parked_internal_line_takes_the_route_only_when_its_turn_opens() {
    let im = ChatKey::new("telegram", "c1", "u1");
    let web = ChatKey::new("web", "tenant", "tenant");
    let mut origins = TurnOrigins::default();
    assert_eq!(
        origins.record(
            "human".into(),
            TurnOrigin::User,
            TurnDisposition::Started,
            im.clone()
        ),
        Some(im.clone()),
        "a human's line addresses the session at once"
    );
    for id in ["note-a", "note-b"] {
        assert_eq!(
            origins.record(
                id.into(),
                TurnOrigin::Internal,
                TurnDisposition::Queued,
                web.clone()
            ),
            None,
            "a parked line leaves the running turn's route alone"
        );
    }
    assert_eq!(
        origins.latest,
        TurnOrigin::User,
        "the human's turn is still the one being answered"
    );
    assert_eq!(
        origins.open("human"),
        None,
        "a submitted turn opening changes nothing"
    );
    assert_eq!(origins.open("note-a"), Some(web.clone()));
    assert_eq!(origins.latest, TurnOrigin::Internal);
    assert_eq!(origins.parked.len(), 1, "note-b waits for its own turn");
    origins.record(
        "task".into(),
        TurnOrigin::Internal,
        TurnDisposition::Queued,
        web.clone(),
    );
    assert_eq!(origins.open("task"), Some(web.clone()));
    assert!(
        origins.parked.is_empty(),
        "a turn opening drops every line parked before it"
    );
    assert_eq!(
        origins.record(
            "joined".into(),
            TurnOrigin::Internal,
            TurnDisposition::Injected,
            web.clone()
        ),
        None
    );
    assert_eq!(
        origins.record(
            "fresh".into(),
            TurnOrigin::Internal,
            TurnDisposition::Started,
            web.clone()
        ),
        Some(web.clone()),
        "an internal line that starts a turn addresses it"
    );
    for n in 0..(PARKED_ROUTES_MAX + 10) {
        origins.record(
            format!("tail-{n}"),
            TurnOrigin::Internal,
            TurnDisposition::Queued,
            web.clone(),
        );
    }
    assert_eq!(origins.parked.len(), PARKED_ROUTES_MAX);
}

#[tokio::test]
async fn cold_pending_tasks_keep_their_routing_even_without_request_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    for routing in [
        TurnRouting::Queue,
        TurnRouting::Queue,
        TurnRouting::Queue,
        TurnRouting::Inject,
    ] {
        crate::pending_turns::enqueue_pending_turn(
            tmp.path(),
            &sid,
            "queued content",
            None,
            false,
            TurnIntent::routed(TurnOrigin::Internal, routing).pending(),
            None,
        )
        .unwrap();
    }
    assert_eq!(
        gateway.drain_and_dispatch_pending_turns(&sid).await.len(),
        4
    );
    assert_eq!(
        *fake.routings.lock().await,
        vec![
            TurnRouting::Queue,
            TurnRouting::Queue,
            TurnRouting::Queue,
            TurnRouting::Inject
        ]
    );
}

// ====================================================================
// GitHub #197 (B) — restart reconcile rebinds by IDENTITY, and two
// parents on one child each get their own answer.
// ====================================================================

/// A daemon that died between BINDING a request and notifying its parent
/// resolves it by the execution turn the answer ran under — never by
/// "the newest turn", which is how an older answer became a newer
/// request's completion. The newer request, whose turn never ran, is still
/// outstanding afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_restart_between_bind_and_notify_resolves_by_identity() {
    use patele_harness::execution::turns_mirror::{append_turn, TurnRecord};
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = "s90";
    // The answer the previous daemon watched land, tagged with the
    // execution turn it ran under.
    append_turn(
        &project_dir,
        child_sid,
        &TurnRecord {
            exec_turn_id: Some("x-first".into()),
            turn_id: format!("{child_sid}-1"),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: String::new(),
            assistant: "the verdict: ship it".into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();
    // Two requests: the first bound to that turn, the second to a turn
    // that never ran (its line is still parked in the adapter's mirror).
    let mut store = patele_harness::DelegationRequests::default();
    for (title, bound) in [("verdict", "x-first"), ("cleanup", "x-second")] {
        let mut request = patele_harness::DelegationRequest::accepted(
            &parent_sid,
            patele_harness::NotifyMode::Final,
            Some(title.to_string()),
            TurnRouting::Queue,
            None,
        );
        request.state = patele_harness::RequestState::Executing;
        request.turn_id = Some(bound.to_string());
        store.accept(request);
    }
    let cleanup_id = store.requests[1].request_id.clone();
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &store,
    )
    .unwrap();

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    let mut notes = vec![];
    for _ in 0..200 {
        notes = patele_notification_turns(&project_dir, &parent_sid);
        if !notes.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(notes.len(), 1, "exactly the request that was answered");
    assert!(notes[0].user.contains("«verdict»"), "{}", notes[0].user);
    assert!(
        !notes[0].user.contains("«cleanup»"),
        "an older answer must never be reported as a newer request's: {}",
        notes[0].user
    );
    assert!(
        notes[0].user.contains("1 still queued"),
        "{}",
        notes[0].user
    );
    // The durable write follows the notification submit, so watch for it
    // rather than assuming it has already landed.
    let mut outstanding = vec![];
    for _ in 0..200 {
        outstanding = patele_harness::read_delegation_requests(&project_dir, child_sid)
            .map(|store| {
                store
                    .outstanding()
                    .map(|request| request.request_id.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if outstanding.len() <= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        outstanding,
        vec![cleanup_id],
        "the request whose turn never ran is still owed"
    );
}

/// A daemon that died between ACCEPTING a request and binding it knows it
/// cannot say whether the vendor ever saw it. That request is left
/// outstanding with delivery UNKNOWN — never resolved off somebody else's
/// boundary, and never reported as confirmed-undelivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_restart_between_accept_and_bind_leaves_delivery_unknown() {
    use patele_harness::execution::turns_mirror::{append_turn, TurnRecord};
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = "s91";
    append_turn(
        &project_dir,
        child_sid,
        &TurnRecord {
            exec_turn_id: Some("x-someone-elses".into()),
            turn_id: format!("{child_sid}-1"),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: String::new(),
            assistant: "an answer to the child's own human".into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();
    let mut store = patele_harness::DelegationRequests::default();
    store.accept(patele_harness::DelegationRequest::accepted(
        &parent_sid,
        patele_harness::NotifyMode::Final,
        Some("never delivered?".into()),
        TurnRouting::Queue,
        None,
    ));
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &store,
    )
    .unwrap();

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        patele_notification_turns(&project_dir, &parent_sid).is_empty(),
        "a turn nobody's request was bound to answers nobody"
    );
    let rows = gateway.lock().await.delegation_request_rows(child_sid, 10);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["state"], serde_json::json!("accepted"), "{rows:?}");
    assert_eq!(
        rows[0]["delivery"]["written"],
        serde_json::json!("unknown"),
        "a crash before the submit returned makes delivery unknowable, \
         and unknown is not `false`: {rows:?}"
    );
}

/// Two parents hire the same child. Each boundary wakes exactly the parent
/// whose request it answered, with that request's own mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn two_parents_on_one_child_each_get_their_own_notification() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (first_parent, child) = delegation_pair(&gateway).await;
    let second_parent = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    {
        let mut gw = gateway.lock().await;
        for (parent, title, turn) in [
            (&first_parent, "for the first", "x-1"),
            (&second_parent, "for the second", "x-2"),
        ] {
            let request_id = gw
                .accept_delegation_request(
                    &DelegationStoreClaim::for_test(&child),
                    parent,
                    patele_harness::NotifyMode::Final,
                    Some(title.to_string()),
                    TurnRouting::Queue,
                    None,
                )
                .expect("the child accepts both requests");
            gw.bind_delegation_request_for_test(
                &DelegationStoreClaim::for_test(&child),
                &request_id,
                turn,
            );
        }
    }
    let boundary = |n: u32, exec: &str, text: &str| crate::delegation::DelegationSignal {
        child_sid: child.clone(),
        turn_id: format!("{child}-{n}"),
        exec_turn_id: Some(exec.to_string()),
        tail: text.to_string(),
        vendor: AgentVendor::Pi,
        host: "local".into(),
        boundary: true,
        vendor_error: false,
        interim_notes: 0,
        covered_turns: vec![format!("{child}-{n}")],
        context_pct: None,
        turn: n as u64,
        error_kind: None,
        conclusion: None,
        continuation: patele_harness::TurnContinuation::Settled,
    };
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(1, "x-1", "the first parent's answer"),
    )
    .await;
    let first = patele_notification_turns(&project_dir, &first_parent);
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].user.contains("«for the first»"));
    assert!(
        patele_notification_turns(&project_dir, &second_parent).is_empty(),
        "the other parent's task has not finished"
    );

    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(2, "x-2", "the second parent's answer"),
    )
    .await;
    let second = patele_notification_turns(&project_dir, &second_parent);
    assert_eq!(second.len(), 1, "{second:?}");
    assert!(second[0].user.contains("«for the second»"));
    assert_eq!(
        patele_notification_turns(&project_dir, &first_parent).len(),
        1,
        "the first parent is not told twice"
    );
}

// ====================================================================
// GitHub #198/#199 (H) — a vendor that wakes its own model answers one
// dispatched task across SEVERAL turns; the receipt is the last of them.
// ====================================================================

/// Measured on excore's s889 (2026-09-06): one `agent{notify:"final"}` call
/// produced seven consecutive pi turns over 47 minutes, each opened by
/// the CLI itself when a background task finished, and the real answer was
/// turn seven. Pre-fix the request was consumed by turn ONE — the parent
/// was woken with a checkpoint, and the answer reached nobody.
///
/// End to end through the pump and the notifier: two non-terminal
/// boundaries followed by the settled one. Exactly one notification, and it
/// carries the last turn's words, the request id and its own title.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_task_spanning_vendor_continuations_notifies_once_at_the_turn_that_answered() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    // ONE fake for both sessions: its event queue and its wakeups are keyed
    // by thread identity, so the test can script the child's turns by hand.
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let shared = Arc::clone(&fake);
    let factory: crate::daemon::AdapterFactory = Arc::new(move |_vendor, _protocol| {
        Arc::clone(&shared) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway = delegation_gateway_with_setup(&project_dir, factory, Some(paths.clone())).await;
    let (parent, child) = delegation_pair(&gateway).await;

    let (request_id, identity, exec_a) = {
        let mut gw = gateway.lock().await;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the long task".into()),
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        let exec_a = gw
            .submit_to_sid(&child, "run the long task".into())
            .await
            .expect("the task is submitted");
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &request_id,
            &exec_a,
        );
        let identity = gw
            .sessions
            .get(&child)
            .expect("the child is live")
            .thread
            .identity
            .clone();
        (request_id, identity, exec_a)
    };

    play_turn(
        &fake,
        &identity,
        &exec_a,
        patele_harness::TurnOpening::Submitted,
        "started the build in the background",
        patele_harness::TurnContinuation::Pending,
    )
    .await;
    let rows = await_request_progress(&gateway, &child, 1).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0]["state"],
        serde_json::json!("executing"),
        "a boundary the vendor will wake itself out of resolves nothing: {rows:?}"
    );
    assert_eq!(
        rows[0]["progress"][0]["turn_id"],
        serde_json::json!(exec_a),
        "the boundary it rode through is on the record: {rows:?}"
    );
    assert!(
        patele_notification_turns(&project_dir, &parent).is_empty(),
        "the parent is not woken by a checkpoint"
    );
    // …and the turn was still BILLED. Every boundary accounts.
    let journal = std::fs::read_to_string(paths.progress_jsonl("alpha")).unwrap_or_default();
    assert!(
        journal.contains(patele_core::progress::CHAT_TURN_COMPLETED) && journal.contains(&exec_a),
        "a non-terminal boundary still pays for its tokens: {journal}"
    );
    // …and the child reads `working`, not `idle`: `chat_turn_completed` is
    // an idle tail, so the row that says the vendor is still holding work
    // has to land after it.
    assert_eq!(activity_of(&paths, &child), "working", "{journal}");
    assert!(
        gateway.lock().await.live_turn_for(&child).is_none(),
        "no turn is in flight between continuations, so nothing can call it stuck"
    );

    // The background task finishes; pi wakes its own model.
    play_turn(
        &fake,
        &identity,
        "x-continuation",
        patele_harness::TurnOpening::VendorContinuation,
        "the build failed, retrying",
        patele_harness::TurnContinuation::Pending,
    )
    .await;
    let rows = await_request_progress(&gateway, &child, 2).await;
    assert_eq!(
        rows[0]["turn_id"],
        serde_json::json!("x-continuation"),
        "the request followed its work onto the turn the vendor opened: {rows:?}"
    );
    assert_eq!(
        rows[0]["progress"].as_array().map(Vec::len),
        Some(2),
        "{rows:?}"
    );
    assert!(
        patele_notification_turns(&project_dir, &parent).is_empty(),
        "still nothing pushed at the second checkpoint"
    );

    // The receipt.
    play_turn(
        &fake,
        &identity,
        "x-receipt",
        patele_harness::TurnOpening::VendorContinuation,
        "DONE · the build is green",
        patele_harness::TurnContinuation::Settled,
    )
    .await;
    let notes = await_notifications(&project_dir, &parent, 1).await;
    assert_eq!(
        notes.len(),
        1,
        "exactly one wake-up for one task: {notes:?}"
    );
    assert!(
        notes[0].user.contains("DONE · the build is green"),
        "{}",
        notes[0].user
    );
    assert!(notes[0].user.contains(&request_id), "{}", notes[0].user);
    assert!(
        notes[0].user.contains("«the long task»"),
        "{}",
        notes[0].user
    );
    // The parent's turn is appended BEFORE the request is committed
    // answered (append-then-notify-then-commit), so the receipt landing is
    // not yet proof the request is resolved — wait for the commit itself.
    let rows = await_request_state(&gateway, &child, "answered").await;
    assert!(
        rows[0]["answered_turn"].as_str().is_some(),
        "the answering ledger row is named: {rows:?}"
    );
}

/// GitHub #199 — a line injected into a running turn is re-run by the CLI
/// as the next prompt, so the turn it JOINED cannot be where it is
/// answered. The joined turn's boundary is non-terminal, the request moves
/// onto the replay turn, and that turn's boundary is the receipt.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn an_injected_request_is_answered_by_the_replay_turn_not_the_one_it_joined() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    let request_id = {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the steer".into()),
                TurnRouting::Inject,
                None,
            )
            .expect("the child accepts the request");
        // Injected: bound to the turn already running.
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &id,
            "x-joined",
        );
        id
    };
    let boundary =
        |n: u32, exec: &str, text: &str, continuation: patele_harness::TurnContinuation| {
            crate::delegation::DelegationSignal {
                child_sid: child.clone(),
                turn_id: format!("{child}-{n}"),
                exec_turn_id: Some(exec.to_string()),
                tail: text.to_string(),
                vendor: AgentVendor::Pi,
                host: "local".into(),
                boundary: true,
                continuation,
                vendor_error: false,
                interim_notes: 0,
                covered_turns: vec![format!("{child}-{n}")],
                context_pct: None,
                turn: n as u64,
                error_kind: None,
                conclusion: None,
            }
        };

    // The turn the line joined ends — with the line still waiting to run.
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(
            1,
            "x-joined",
            "answering what I was already doing",
            patele_harness::TurnContinuation::Replay,
        ),
    )
    .await;
    assert!(
        patele_notification_turns(&project_dir, &parent).is_empty(),
        "the joined turn did not answer the steer"
    );

    // The CLI re-runs the injected line as the next prompt.
    {
        let mut gw = gateway.lock().await;
        assert!(gw.rebind_delegation_continuation(
            &DelegationStoreClaim::for_test(&child),
            "x-joined",
            "x-replay",
        ));
    }
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(
            2,
            "x-replay",
            "and here is the answer to your steer",
            patele_harness::TurnContinuation::Settled,
        ),
    )
    .await;
    let notes = patele_notification_turns(&project_dir, &parent);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0]
            .user
            .contains("and here is the answer to your steer"),
        "{}",
        notes[0].user
    );
    assert!(notes[0].user.contains(&request_id), "{}", notes[0].user);
}

/// The shared-fake fixture for a scripted child: one request accepted,
/// submitted and bound to `exec_a`, with the child's thread identity so
/// the test can play its turns by hand.
async fn scripted_child(
    project_dir: &std::path::Path,
    paths: patele_core::PatelePaths,
) -> (
    Arc<tokio::sync::Mutex<Gateway>>,
    Arc<FakeAdapter>,
    String,
    String,
    String,
    String,
    String,
) {
    // The fake's vendor MATCHES the sessions `delegation_pair` creates
    // (compat `create_session_api`, Pi stream-json): a fake that
    // disagrees with its session's vendor is not a faithful double.
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let shared = Arc::clone(&fake);
    let factory: crate::daemon::AdapterFactory = Arc::new(move |_vendor, _protocol| {
        Arc::clone(&shared) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway = delegation_gateway_with_setup(project_dir, factory, Some(paths)).await;
    let (parent, child) = delegation_pair(&gateway).await;
    let (request_id, identity, exec_a) = {
        let mut gw = gateway.lock().await;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the long task".into()),
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        let exec_a = gw
            .submit_to_sid(&child, "run the long task".into())
            .await
            .expect("the task is submitted");
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &request_id,
            &exec_a,
        );
        let identity = gw
            .sessions
            .get(&child)
            .expect("the child is live")
            .thread
            .identity
            .clone();
        (request_id, identity, exec_a)
    };
    (gateway, fake, parent, child, request_id, identity, exec_a)
}

/// excore s1190 (2026-09-20) — the planner injected a status ping into the
/// maker's 3.5-hour turn; pi showed it to the model as a queued-command
/// preview, the model answered it inside the final report, and no replay
/// turn ever opened. The adapter cannot see whether a replay is coming, so
/// the boundary is held for a grace and then — nothing having claimed the
/// work — delivered as the answer. Both the original task and the injected
/// ping resolve off it; the parent is woken once.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_replay_boundary_nobody_replays_is_the_answer_after_the_grace() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let (gateway, fake, parent, child, request_id, identity, exec_a) =
        scripted_child(&project_dir, paths).await;
    let ping_id = {
        let mut gw = gateway.lock().await;
        gw.set_replay_grace_for_tests(std::time::Duration::from_millis(200));
        let ping_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("status ping".into()),
                TurnRouting::Inject,
                None,
            )
            .expect("the child accepts the ping");
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &ping_id,
            &exec_a,
        );
        ping_id
    };

    play_turn(
        &fake,
        &identity,
        &exec_a,
        patele_harness::TurnOpening::Submitted,
        "DONE · compose unified; status: branch tip abc, all gates green",
        patele_harness::TurnContinuation::Replay,
    )
    .await;

    // The grace runs out with no continuation: the parent is woken ONCE by
    // the boundary the ping joined, the one notification naming both
    // requests it resolved (F-GOV-233).
    let notes = await_notifications(&project_dir, &parent, 1).await;
    let rows = await_request_state(&gateway, &child, "answered").await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let _ = notes;
    let notes = patele_notification_turns(&project_dir, &parent);
    assert_eq!(notes.len(), 1, "one wake-up for the turn: {notes:?}");
    let note = &notes[0].user;
    assert!(
        note.contains("compose unified"),
        "the joined turn's answer is what is delivered: {note}"
    );
    assert_eq!(
        note.matches("compose unified").count(),
        1,
        "the answer is told once: {note}"
    );
    assert!(
        note.contains(&request_id) && note.contains(&ping_id),
        "the notification names every request it settles: {note}"
    );
    assert!(
        rows.iter()
            .all(|row| row["state"] == serde_json::json!("answered")),
        "both requests resolved off the held boundary: {rows:?}"
    );
    assert!(
        rows.iter()
            .all(|row| row["progress"].as_array().map(Vec::len) == Some(1)),
        "the trail still says the boundary was held first: {rows:?}"
    );
    assert!(
        gateway
            .lock()
            .await
            .delegations
            .get(&child)
            .is_none_or(|mirror| mirror.provisional.is_empty()),
        "nothing is left held"
    );
}

/// F-GOV-233 (excore s1390 → s1403, 2026-10-19) — the parent steered
/// sixteen lines into one long running turn; when it ended, every request
/// bound to it got its own copy of the same answer: sixteen identical
/// notifications in one second. A turn has ONE answer, so a parent is told
/// once, the notification naming every request of its that the turn
/// settles. Each request is still resolved and recorded on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn steers_into_one_turn_are_answered_by_one_notification() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let (gateway, fake, parent, child, request_id, identity, exec_a) =
        scripted_child(&project_dir, paths).await;
    let mut ids = vec![request_id];
    {
        let mut gw = gateway.lock().await;
        for n in 0..15 {
            let id = gw
                .accept_delegation_request(
                    &DelegationStoreClaim::for_test(&child),
                    &parent,
                    if n % 2 == 0 {
                        patele_harness::NotifyMode::Brief
                    } else {
                        patele_harness::NotifyMode::Final
                    },
                    None,
                    TurnRouting::Inject,
                    None,
                )
                .expect("the child accepts the steer");
            gw.bind_delegation_request_for_test(
                &DelegationStoreClaim::for_test(&child),
                &id,
                &exec_a,
            );
            ids.push(id);
        }
    }

    play_turn(
        &fake,
        &identity,
        &exec_a,
        patele_harness::TurnOpening::Submitted,
        "HANDOFF written: runbook, inventory, proofs",
        patele_harness::TurnContinuation::Settled,
    )
    .await;

    let _ = await_notifications(&project_dir, &parent, 1).await;
    let _ = await_request_state(&gateway, &child, "answered").await;
    let rows = gateway.lock().await.delegation_request_rows(&child, 100);
    assert_eq!(rows.len(), 16, "{rows:?}");
    assert!(
        rows.iter()
            .all(|row| row["state"] == serde_json::json!("answered")),
        "every steer is settled on its own: {rows:?}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let notes = patele_notification_turns(&project_dir, &parent);
    assert_eq!(notes.len(), 1, "one notification for one turn: {notes:?}");
    let note = &notes[0].user;
    assert_eq!(note.matches("HANDOFF written").count(), 1, "{note}");
    assert!(note.contains("answers 16 requests"), "{note}");
    for id in &ids {
        assert!(note.contains(id.as_str()), "{id} is named: {note}");
    }
    assert!(
        !note.contains("still queued"),
        "nothing is left owed: {note}"
    );
}

/// F-GOV-233, second half — a turn that ends WITHOUT saying anything (a
/// "no reply needed" note legacy harness acknowledged silently) still ended: the
/// request bound to it is settled, and the parent hears "(no reply)"
/// instead of that request sitting `executing` for good, counted as
/// "still queued" in every later notification.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_turn_that_says_nothing_still_settles_its_request() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let (gateway, fake, parent, child, _first, identity, exec_a) =
        scripted_child(&project_dir, paths).await;
    // The first task's turn answers normally — it also settles whatever
    // answer the dispatch left pending, so the silent turn below starts
    // from nothing, as a live child's does.
    play_turn(
        &fake,
        &identity,
        &exec_a,
        patele_harness::TurnOpening::Submitted,
        "README ready",
        patele_harness::TurnContinuation::Settled,
    )
    .await;
    let _ = await_notifications(&project_dir, &parent, 1).await;
    let _ = await_request_state(&gateway, &child, "answered").await;
    // The in-memory row settles before the durable store write finishes;
    // accepting the next request reloads the store from disk, so wait for
    // the answered row to land on disk before accepting another request.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let store =
            patele_harness::read_delegation_requests(&project_dir, &child).unwrap_or_default();
        if store
            .requests
            .iter()
            .all(|r| r.state == patele_harness::RequestState::Answered)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "first request never persisted as answered: {:?}",
            store.requests
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let exec_b = "exec-silent";
    let note_id = {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Brief,
                Some("no reply needed".into()),
                TurnRouting::Inject,
                None,
            )
            .expect("the child accepts the note");
        gw.bind_delegation_request_for_test(&DelegationStoreClaim::for_test(&child), &id, exec_b);
        id
    };
    play_turn(
        &fake,
        &identity,
        exec_b,
        patele_harness::TurnOpening::Submitted,
        "",
        patele_harness::TurnContinuation::Settled,
    )
    .await;

    let notes = await_notifications(&project_dir, &parent, 2).await;
    let note = &notes.last().expect("the silent turn's notification").user;
    assert!(note.contains(&note_id), "{note}");
    assert!(note.contains("(no reply)"), "{note}");
    assert!(
        !note.contains("README ready"),
        "never another turn's answer: {note}"
    );
    // The parent notification lands as soon as the answer turn is mirrored;
    // the delegation-row settlement is a separate durable write that can
    // complete a tick later. Poll briefly instead of racing it.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = gateway.lock().await.delegation_request_rows(&child, 10);
        if rows
            .iter()
            .all(|row| row["state"] == serde_json::json!("answered"))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "nothing is left executing: {rows:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// The other half of the same contract: when pi DOES re-run the
/// injected line, the replay turn opens within the grace and takes the
/// work with it. The held boundary is dropped unspoken, and the replay
/// turn's receipt is the one notification the parent gets.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_replay_boundary_the_vendor_does_replay_waits_for_the_replay_turn() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let (gateway, fake, parent, child, request_id, identity, exec_a) =
        scripted_child(&project_dir, paths).await;
    gateway
        .lock()
        .await
        .set_replay_grace_for_tests(std::time::Duration::from_millis(300));

    play_turn(
        &fake,
        &identity,
        &exec_a,
        patele_harness::TurnOpening::Submitted,
        "noted your steer, finishing the current step first",
        patele_harness::TurnContinuation::Replay,
    )
    .await;
    let rows = await_request_progress(&gateway, &child, 1).await;
    assert_eq!(rows[0]["state"], serde_json::json!("executing"), "{rows:?}");
    // The CLI pops the queue and re-runs the line: a turn the vendor opened
    // by itself, continuing `exec_a`.
    play_turn(
        &fake,
        &identity,
        "x-replay",
        patele_harness::TurnOpening::VendorContinuation,
        "DONE · here is the answer to your steer",
        patele_harness::TurnContinuation::Settled,
    )
    .await;
    let notes = await_notifications(&project_dir, &parent, 1).await;
    assert!(
        notes[0].user.contains("answer to your steer"),
        "the replay turn's receipt is the notification: {}",
        notes[0].user
    );
    assert!(notes[0].user.contains(&request_id), "{}", notes[0].user);
    await_request_state(&gateway, &child, "answered").await;
    // …and the grace, when it lapses, finds nothing held: no second
    // wake-up off the boundary that was only a checkpoint.
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    let notes = patele_notification_turns(&project_dir, &parent);
    assert_eq!(
        notes.len(),
        1,
        "the held boundary was dropped when the replay claimed the work: {notes:?}"
    );
}

/// The process-gone backstop. A boundary held open for background work
/// (`Pending`, unbounded) is never delivered while the child lives — but
/// once the child is released, the process that would have woken it is
/// gone, and so the held boundary IS the answer. Same rule as the startup
/// reconcile, applied at release, so a parent is woken at the release
/// instead of at the next human message (excore s1190: 20:39, not 02:16).
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn an_idle_release_answers_a_boundary_the_vendor_never_came_back_for() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let paths = patele_core::PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let (gateway, fake, parent, child, request_id, identity, exec_a) =
        scripted_child(&project_dir, paths).await;

    play_turn(
        &fake,
        &identity,
        &exec_a,
        patele_harness::TurnOpening::Submitted,
        "DONE · report written; a Monitor is still watching the deploy",
        patele_harness::TurnContinuation::Pending,
    )
    .await;
    let rows = await_request_progress(&gateway, &child, 1).await;
    assert_eq!(rows[0]["state"], serde_json::json!("executing"), "{rows:?}");
    assert!(
        patele_notification_turns(&project_dir, &parent).is_empty(),
        "while the child lives, a background hold wakes nobody"
    );

    // The child goes quiet past its idle TTL and is released.
    {
        let mut gw = gateway.lock().await;
        gw.set_sessions_config(patele_core::SessionsConfig {
            idle_release_secs: 1,
            ..Default::default()
        });
        gw.backdate_residency_for_tests(&child, std::time::Duration::from_secs(600));
    }
    let released = Gateway::idle_release_tick(&gateway).await;
    assert_eq!(released, vec![child.clone()], "only the child was ripe");

    let notes = await_notifications(&project_dir, &parent, 1).await;
    assert!(
        notes[0].user.contains("report written"),
        "the held boundary is delivered as the answer: {}",
        notes[0].user
    );
    assert!(notes[0].user.contains(&request_id), "{}", notes[0].user);
    let rows = await_request_state(&gateway, &child, "answered").await;
    assert!(
        rows[0]["answered_turn"].as_str().is_some(),
        "the answering row is named: {rows:?}"
    );
}

/// A line injected into a running turn joined a turn the harness is
/// already observed executing, so its request reads `executing` at once —
/// not `submitted` until a `TurnOpened` that already happened is seen
/// again (excore s1190's status ping sat `submitted` through the turn that
/// answered it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_injected_request_is_executing_from_its_binding() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    let claim = Gateway::claim_delegation_store(&gateway, &child).await;
    let mut ids = Vec::new();
    for (routing, disposition) in [
        (TurnRouting::Inject, TurnDisposition::Injected),
        (TurnRouting::Queue, TurnDisposition::Started),
        (TurnRouting::Queue, TurnDisposition::Queued),
    ] {
        let id = gateway
            .lock()
            .await
            .accept_delegation_request(
                &claim,
                &parent,
                patele_harness::NotifyMode::Final,
                None,
                routing,
                None,
            )
            .expect("the child accepts the request");
        Gateway::bind_delegation_request_shared(
            Arc::clone(&gateway),
            &claim,
            &id,
            &TurnReceipt::for_test("x-running", disposition),
        )
        .await
        .expect("the binding is durable");
        ids.push(id);
    }
    drop(claim);
    let gw = gateway.lock().await;
    let states: Vec<_> = ids
        .iter()
        .map(|id| gw.delegation_request_state(&child, id).unwrap())
        .collect();
    assert_eq!(
        states,
        vec![
            patele_harness::RequestState::Executing,
            patele_harness::RequestState::Submitted,
            patele_harness::RequestState::Queued,
        ],
        "only the injected line joined a turn already observed running"
    );
}

/// A non-terminal boundary claims nothing for delivery: a restart must not
/// find a completion owed for a turn nobody was told about. It also never
/// enters the dedup set, so the turn that DOES answer is still deliverable.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_non_terminal_boundary_leaves_no_delivery_claim_behind() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Brief,
                None,
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        gw.bind_delegation_request_for_test(&DelegationStoreClaim::for_test(&child), &id, "x-a");
    }
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        crate::delegation::DelegationSignal {
            child_sid: child.clone(),
            turn_id: format!("{child}-1"),
            exec_turn_id: Some("x-a".into()),
            tail: "a checkpoint".into(),
            vendor: AgentVendor::Pi,
            host: "local".into(),
            boundary: true,
            continuation: patele_harness::TurnContinuation::Pending,
            vendor_error: false,
            interim_notes: 0,
            covered_turns: vec![format!("{child}-1")],
            context_pct: None,
            turn: 1,
            error_kind: None,
            conclusion: None,
        },
    )
    .await;
    let store = patele_harness::read_delegation_requests(&project_dir, &child)
        .expect("the child's record is on disk");
    assert!(
        store.owed_deliveries().next().is_none(),
        "nothing was claimed for delivery: {store:?}"
    );
    assert!(
        store.notified_turns.is_empty(),
        "and nothing was recorded as delivered: {store:?}"
    );
    assert!(
        !store.requests[0].notified,
        "the parent has not been told: {store:?}"
    );
}

/// `brief` and `final` share the wake-up POINT, so neither may be woken by
/// a boundary the vendor will wake itself out of.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn neither_notify_mode_wakes_on_a_non_terminal_boundary() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    for mode in [
        patele_harness::NotifyMode::Final,
        patele_harness::NotifyMode::Brief,
    ] {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                mode,
                None,
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        gw.bind_delegation_request_for_test(&DelegationStoreClaim::for_test(&child), &id, "x-a");
    }
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        crate::delegation::DelegationSignal {
            child_sid: child.clone(),
            turn_id: format!("{child}-1"),
            exec_turn_id: Some("x-a".into()),
            tail: "a checkpoint both parents would love to be spared".into(),
            vendor: AgentVendor::Pi,
            host: "local".into(),
            boundary: true,
            continuation: patele_harness::TurnContinuation::Pending,
            vendor_error: false,
            interim_notes: 0,
            covered_turns: vec![format!("{child}-1")],
            context_pct: None,
            turn: 1,
            error_kind: None,
            conclusion: None,
        },
    )
    .await;
    assert!(
        patele_notification_turns(&project_dir, &parent).is_empty(),
        "no mode wakes on a boundary that answered nothing"
    );
    let rows = gateway.lock().await.delegation_request_rows(&child, 10);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter()
            .all(|row| row["progress"].as_array().map(Vec::len) == Some(1)),
        "both requests recorded the boundary they rode through: {rows:?}"
    );
}

/// Script one vendor turn onto the fake: start, one answer, boundary.
async fn play_turn(
    fake: &FakeAdapter,
    identity: &str,
    turn_id: &str,
    opening: patele_harness::TurnOpening,
    text: &str,
    continuation: patele_harness::TurnContinuation,
) {
    {
        let mut queue = fake.events.lock().await;
        queue.push_back((
            identity.to_string(),
            ThreadEvent::TurnStarted {
                turn_id: turn_id.to_string(),
                opening,
            },
        ));
        // An empty `text` is a turn that said nothing at all: no answer
        // item, as a vendor that acknowledges silently reports it.
        if !text.is_empty() {
            queue.push_back((
                identity.to_string(),
                ThreadEvent::ItemCompleted {
                    item: patele_harness::ThreadItem {
                        id: format!("{turn_id}-msg"),
                        details: ThreadItemDetails::AgentMessage(text.to_string()),
                    },
                },
            ));
        }
        queue.push_back((
            identity.to_string(),
            ThreadEvent::TurnCompleted {
                turn_id: turn_id.to_string(),
                usage: patele_harness::UnifiedTokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 500,
                    ..Default::default()
                },
                model: Some("claude-sonnet-4-6".into()),
                conclusion: None,
                continuation,
            },
        ));
    }
    fake.wake(identity);
}

/// Wait until the child's first request has ridden through `n` non-terminal
/// boundaries, then answer its rows.
///
/// The notifier is a task of its own, so nothing about the pump's write
/// says it has run yet. The progress trail is the notifier's OWN output and
/// therefore the honest cue — and because `TurnOpened` precedes the
/// boundary signal on the same channel, seeing it also means the executing
/// mark has landed.
async fn await_request_progress(
    gateway: &Arc<tokio::sync::Mutex<Gateway>>,
    child: &str,
    n: usize,
) -> Vec<serde_json::Value> {
    for _ in 0..400 {
        let rows = gateway.lock().await.delegation_request_rows(child, 10);
        if rows
            .first()
            .and_then(|row| row["progress"].as_array().map(Vec::len))
            == Some(n)
        {
            return rows;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the request never recorded {n} non-terminal boundaries");
}

/// Wait until the child's first request reaches `state`.
async fn await_request_state(
    gateway: &Arc<tokio::sync::Mutex<Gateway>>,
    child: &str,
    state: &str,
) -> Vec<serde_json::Value> {
    for _ in 0..400 {
        let rows = gateway.lock().await.delegation_request_rows(child, 10);
        if rows.first().map(|row| &row["state"]) == Some(&serde_json::json!(state)) {
            return rows;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the request never reached {state}");
}

async fn await_notifications(
    project_dir: &std::path::Path,
    parent: &str,
    n: usize,
) -> Vec<patele_harness::execution::turns_mirror::TurnRecord> {
    for _ in 0..200 {
        let notes = patele_notification_turns(project_dir, parent);
        if notes.len() >= n {
            return notes;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the parent never received {n} notifications");
}

/// The activity word every parent-facing surface resolves for a session —
/// the shared `patele_core::stall` resolver, off the same journal.
fn activity_of(paths: &patele_core::PatelePaths, sid: &str) -> String {
    let body = std::fs::read_to_string(paths.progress_jsonl("alpha")).unwrap_or_default();
    let events: Vec<serde_json::Value> = body
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    patele_core::stall::classify_progress_activity_for_sid(&events, sid, 0, chrono::Utc::now())
        .status
        .activity
        .to_string()
}

/// GitHub #198/#199, checker — a restart must deliver the turn that
/// ANSWERED, not one the vendor later continued past.
///
/// The request's binding is moved forward as each continuation turn opens,
/// and that move is a different durable write from the turn itself. When
/// the daemon dies in between (or the move cannot be persisted at all) the
/// record still points at the intermediate turn while the answer is
/// already on disk. Trusting the record there handed the parent a
/// checkpoint and dropped the answer — the same failure as before the fix,
/// arrived at from the other side. The chain edge lives on the rows, so
/// the reconcile walks it and rebinds.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_restart_delivers_the_turn_that_answered_not_the_one_it_continued() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = "s90";
    // A: the checkpoint, ended while a background task was still running.
    chain_turn(&project_dir, child_sid, 1, "x-a", None, "started the build");
    // B: the turn pi opened by ITSELF when that task finished.
    chain_turn(
        &project_dir,
        child_sid,
        2,
        "x-b",
        Some("x-a"),
        "DONE · the build is green",
    );

    // …and a record whose rebind never reached disk: still on A, with A
    // already marked as a boundary it only rode through.
    let mut store = patele_harness::DelegationRequests::default();
    let mut request = patele_harness::DelegationRequest::accepted(
        &parent_sid,
        patele_harness::NotifyMode::Final,
        Some("the long task".into()),
        TurnRouting::Queue,
        None,
    );
    request.state = patele_harness::RequestState::Executing;
    request.turn_id = Some("x-a".into());
    request.note_progress("x-a");
    let request_id = request.request_id.clone();
    store.accept(request);
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &store,
    )
    .unwrap();

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    let notes = await_notifications(&project_dir, &parent_sid, 1).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].user.contains("DONE · the build is green"),
        "the answer, not the checkpoint: {}",
        notes[0].user
    );
    assert!(
        !notes[0].user.contains("started the build"),
        "{}",
        notes[0].user
    );
    assert!(notes[0].user.contains(&request_id), "{}", notes[0].user);
}

/// …and when nothing later is recorded, the checkpoint IS the answer: the
/// child's process died with the previous daemon, so the continuation its
/// trail was waiting for can never come. The parent is woken off the last
/// recorded boundary instead of never (excore s1190, 2026-09-20).
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_restart_answers_off_the_last_boundary_when_nothing_later_was_recorded() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = "s91";
    chain_turn(&project_dir, child_sid, 1, "x-a", None, "started the build");
    let mut store = patele_harness::DelegationRequests::default();
    let mut request = patele_harness::DelegationRequest::accepted(
        &parent_sid,
        patele_harness::NotifyMode::Final,
        Some("the long task".into()),
        TurnRouting::Queue,
        None,
    );
    request.state = patele_harness::RequestState::Executing;
    request.turn_id = Some("x-a".into());
    request.note_progress("x-a");
    store.accept(request);
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &store,
    )
    .unwrap();

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    let notes = await_notifications(&project_dir, &parent_sid, 1).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].user.contains("started the build"),
        "the last recorded boundary is the answer once nothing can continue it: {}",
        notes[0].user
    );
    let rows = await_request_state(&gateway, child_sid, "answered").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0]["progress"].as_array().map(Vec::len),
        Some(1),
        "the trail still says it was held first: {rows:?}"
    );
}

/// Two rows continuing one turn is a shape nothing should produce; if it
/// ever appears, the answer is `unknown`, never a coin toss.
#[test]
fn a_forked_turn_chain_is_unprovable_never_guessed() {
    use patele_harness::execution::turns_mirror::TurnRecord;
    let row = |turn: &str, exec: &str, continues: Option<&str>| TurnRecord {
        turn_id: turn.into(),
        exec_turn_id: Some(exec.into()),
        continues_exec_turn: continues.map(str::to_string),
        ts: chrono::Utc::now(),
        vendor: "claude".into(),
        role: String::new(),
        user: String::new(),
        assistant: "x".into(),
        conclusion: None,
        usage: serde_json::Value::Null,
        status: None,
        tool_calls: vec![],
        attachments: vec![],
        outcome: None,
        error_kind: None,
        error: None,
    };
    let bind = |store: &mut patele_harness::DelegationRequests, turn: &str| {
        let mut request = patele_harness::DelegationRequest::accepted(
            "s1",
            patele_harness::NotifyMode::Final,
            None,
            TurnRouting::Queue,
            None,
        );
        request.state = patele_harness::RequestState::Executing;
        request.turn_id = Some(turn.into());
        store.accept(request);
    };

    let mut store = patele_harness::DelegationRequests::default();
    bind(&mut store, "x-a");
    repair_continuation_bindings(
        &mut store,
        &[
            row("t-1", "x-a", None),
            row("t-2", "x-b", Some("x-a")),
            row("t-3", "x-c", Some("x-a")),
        ],
    );
    assert!(
        store.requests[0].bind_error.is_some(),
        "{:?}",
        store.requests[0]
    );
    assert_eq!(store.requests[0].turn_id.as_deref(), Some("x-a"));

    // A clean chain walks all the way to its last recorded turn.
    let mut store = patele_harness::DelegationRequests::default();
    bind(&mut store, "x-a");
    repair_continuation_bindings(
        &mut store,
        &[
            row("t-1", "x-a", None),
            row("t-2", "x-b", Some("x-a")),
            row("t-3", "x-c", Some("x-b")),
        ],
    );
    assert_eq!(store.requests[0].bind_error, None);
    assert_eq!(store.requests[0].turn_id.as_deref(), Some("x-c"));

    // A cycle is unprovable too, and terminates.
    let mut store = patele_harness::DelegationRequests::default();
    bind(&mut store, "x-a");
    repair_continuation_bindings(
        &mut store,
        &[
            row("t-2", "x-b", Some("x-a")),
            row("t-3", "x-a", Some("x-b")),
        ],
    );
    assert!(store.requests[0].bind_error.is_some());
}

/// Append one turn of a vendor-continuation chain to a child's ledger.
fn chain_turn(
    project_dir: &std::path::Path,
    child_sid: &str,
    seq: u32,
    exec_turn_id: &str,
    continues: Option<&str>,
    assistant: &str,
) {
    patele_harness::execution::turns_mirror::append_turn(
        project_dir,
        child_sid,
        &patele_harness::execution::turns_mirror::TurnRecord {
            turn_id: format!("{child_sid}-{seq}"),
            exec_turn_id: Some(exec_turn_id.to_string()),
            continues_exec_turn: continues.map(str::to_string),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: String::new(),
            assistant: assistant.to_string(),
            conclusion: None,
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
        },
    )
    .unwrap();
}

/// GitHub #197 (B) — a boundary NO request is bound to answers nobody.
///
/// The child's own human asks it something, or a recovered turn ends, or an
/// injected message completes: the outstanding requests are not that turn's
/// to resolve. Falling back to "resolve everything submitted" — which is
/// what the code did — handed an unrelated turn's answer to queued work and
/// closed the request that was still waiting for its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_boundary_nothing_is_bound_to_answers_nobody() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    let request_id = {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the dispatched task".into()),
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        // Submitted, bound to the turn its own line will open.
        gw.bind_delegation_request_for_test(&DelegationStoreClaim::for_test(&child), &id, "x-mine");
        id
    };
    let boundary = |n: u32, exec: &str, text: &str| crate::delegation::DelegationSignal {
        child_sid: child.clone(),
        turn_id: format!("{child}-{n}"),
        exec_turn_id: Some(exec.to_string()),
        tail: text.to_string(),
        vendor: AgentVendor::Pi,
        host: "local".into(),
        boundary: true,
        vendor_error: false,
        interim_notes: 0,
        covered_turns: vec![format!("{child}-{n}")],
        context_pct: None,
        turn: n as u64,
        error_kind: None,
        conclusion: None,
        continuation: patele_harness::TurnContinuation::Settled,
    };

    // Somebody else's turn ends on this child.
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(1, "x-someone-elses", "an answer to the child's own human"),
    )
    .await;
    assert!(
        patele_notification_turns(&project_dir, &parent).is_empty(),
        "a turn nobody's request is bound to notifies nobody"
    );
    let rows = gateway.lock().await.delegation_request_rows(&child, 10);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0]["state"],
        serde_json::json!("submitted"),
        "the request keeps waiting for its OWN turn: {rows:?}"
    );

    // …and when that turn ends, it is answered — by identity.
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(2, "x-mine", "the answer this request asked for"),
    )
    .await;
    let notes = patele_notification_turns(&project_dir, &parent);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].user.contains("«the dispatched task»"),
        "{}",
        notes[0].user
    );
    assert!(notes[0].user.contains(&request_id), "{}", notes[0].user);
}

/// GitHub #197 (B, R3) — two parents dispatch to one child at the same
/// time. Every store mutation goes through that child's single claim, so
/// neither read-modify-write can lose the other's request or its binding —
/// and two `atomic_write_durable` calls cannot race their shared `.tmp`
/// file into a failed rename.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_dispatches_to_one_child_keep_both_requests_and_bindings() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (first_parent, child) = delegation_pair(&gateway).await;
    let second_parent = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    // Enough rounds that an unserialized read-modify-write is certain to
    // interleave at least once; each round is a fresh pair of dispatches.
    for round in 0..12u32 {
        let mut tasks = Vec::new();
        for (parent, label, notify) in [
            (
                first_parent.clone(),
                format!("first-{round}"),
                patele_harness::NotifyMode::Final,
            ),
            (
                second_parent.clone(),
                format!("second-{round}"),
                patele_harness::NotifyMode::Brief,
            ),
        ] {
            let gateway = Arc::clone(&gateway);
            let child = child.clone();
            tasks.push(tokio::spawn(async move {
                let claim = Gateway::claim_delegation_store(&gateway, &child).await;
                let id = Gateway::accept_delegation_request_shared(
                    Arc::clone(&gateway),
                    &claim,
                    &parent,
                    notify,
                    Some(label.clone()),
                    TurnRouting::Queue,
                    None,
                    GatewayDeadline::start(),
                )
                .await
                .expect("the store accepts under its own claim")
                .expect("the child is resolvable");
                Gateway::bind_delegation_request_shared(
                    Arc::clone(&gateway),
                    &claim,
                    &id,
                    &TurnReceipt::for_test(&format!("x-{label}"), TurnDisposition::Queued),
                )
                .await
                .expect("the binding is durable");
                (id, parent, label)
            }));
        }
        let mut expected = Vec::new();
        for task in tasks {
            expected.push(task.await.expect("neither dispatch panics"));
        }
        let store = patele_harness::read_delegation_requests(&project_dir, &child)
            .expect("the durable record survives both writers");
        for (id, parent, label) in &expected {
            let request = store
                .get(id)
                .unwrap_or_else(|| panic!("round {round}: {label} was overwritten: {store:?}"));
            assert_eq!(&request.parent_sid, parent, "round {round}: {store:?}");
            assert_eq!(request.title.as_deref(), Some(label.as_str()));
            assert_eq!(
                request.turn_id.as_deref(),
                Some(format!("x-{label}").as_str()),
                "round {round}: a binding was lost: {store:?}"
            );
        }
    }
    let store = patele_harness::read_delegation_requests(&project_dir, &child).unwrap();
    assert_eq!(store.outstanding().count(), 24, "{store:?}");
    assert_eq!(
        store
            .outstanding()
            .filter(|r| r.notify == patele_harness::NotifyMode::Final)
            .count(),
        12,
        "each request keeps its OWN notify mode: {store:?}"
    );
}

/// GitHub #197 — one boundary, two deliveries, ONE notification.
///
/// The startup reconcile races the live notifier for the same completed
/// turn (and a commit that aborts leaves the same work to a retry). The
/// dedup key used to be written at COMMIT time — after the notification had
/// already gone out — so both deliveries planned against an unresolved
/// request and the parent was woken twice for one answer. The boundary is
/// now spent under the same lock that reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_boundary_delivered_twice_notifies_the_parent_once() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the only task".into()),
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        gw.bind_delegation_request_for_test(&DelegationStoreClaim::for_test(&child), &id, "x-1");
    }
    let boundary = || crate::delegation::DelegationSignal {
        child_sid: child.clone(),
        turn_id: format!("{child}-1"),
        exec_turn_id: Some("x-1".into()),
        tail: "the answer".into(),
        vendor: AgentVendor::Pi,
        host: "local".into(),
        boundary: true,
        vendor_error: false,
        interim_notes: 0,
        covered_turns: vec![format!("{child}-1")],
        context_pct: None,
        turn: 1,
        error_kind: None,
        conclusion: None,
        continuation: patele_harness::TurnContinuation::Settled,
    };
    // Both deliveries in flight at once, exactly as a startup reconcile and
    // the live pump would be.
    let (first, second) = tokio::join!(
        Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), boundary()),
        Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), boundary()),
    );
    let _ = (first, second);
    let notes = patele_notification_turns(&project_dir, &parent);
    assert_eq!(
        notes.len(),
        1,
        "one boundary owes the parent exactly one wake-up: {notes:?}"
    );
    // …and the store agrees, durably, that it was told.
    let store = patele_harness::read_delegation_requests(&project_dir, &child)
        .expect("the record survives both deliveries");
    assert_eq!(store.requests.len(), 1, "{store:?}");
    assert_eq!(
        store.requests[0].state,
        patele_harness::RequestState::Answered,
        "{store:?}"
    );
    assert!(store.requests[0].notified, "{store:?}");
}

/// GitHub #197 — an accept racing a delivery cannot un-claim the boundary.
///
/// The plan's decision (dedup key in, requests resolved) lived only in the
/// mirror until the commit. The accept path read-modify-writes the same
/// file, so an accept in between put back a store in which the boundary had
/// never been answered — the parent had already been told, and a restart
/// reconcile told it again. The plan now persists under its claim before
/// releasing it, and the accept reads inside the claim, so what reaches the
/// disk always contains the claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_accept_racing_a_delivery_cannot_unclaim_the_boundary() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the answered task".into()),
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        gw.bind_delegation_request_for_test(&DelegationStoreClaim::for_test(&child), &id, "x-1");
    }
    let signal = crate::delegation::DelegationSignal {
        child_sid: child.clone(),
        turn_id: format!("{child}-1"),
        exec_turn_id: Some("x-1".into()),
        tail: "the answer".into(),
        vendor: AgentVendor::Pi,
        host: "local".into(),
        boundary: true,
        vendor_error: false,
        interim_notes: 0,
        covered_turns: vec![format!("{child}-1")],
        context_pct: None,
        turn: 1,
        error_kind: None,
        conclusion: None,
        continuation: patele_harness::TurnContinuation::Settled,
    };
    // A follow-up dispatch lands while the boundary is being delivered.
    let accepting = {
        let gateway = Arc::clone(&gateway);
        let (parent, child) = (parent.clone(), child.clone());
        tokio::spawn(async move {
            let claim = Gateway::claim_delegation_store(&gateway, &child).await;
            Gateway::accept_delegation_request_shared(
                Arc::clone(&gateway),
                &claim,
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the follow-up".into()),
                TurnRouting::Queue,
                None,
                GatewayDeadline::start(),
            )
            .await
        })
    };
    Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), signal).await;
    accepting
        .await
        .expect("the accept task does not panic")
        .expect("the accept succeeds")
        .expect("the child is resolvable");

    let notes = patele_notification_turns(&project_dir, &parent);
    assert_eq!(notes.len(), 1, "{notes:?}");
    // The DISK is what a restart reads. It must show the boundary claimed.
    let store = patele_harness::read_delegation_requests(&project_dir, &child)
        .expect("the record survives both writers");
    let answered = store
        .requests
        .iter()
        .find(|request| request.title.as_deref() == Some("the answered task"))
        .unwrap_or_else(|| panic!("the answered request is gone: {store:?}"));
    assert_eq!(
        answered.state,
        patele_harness::RequestState::Answered,
        "an accept must not put back a store where this was never answered: {store:?}"
    );
    assert!(
        store
            .notified_turns
            .iter()
            .any(|turn| turn == &format!("{child}-1")),
        "the boundary is recorded as delivered, so a reconcile skips it: {store:?}"
    );
    assert!(
        store
            .requests
            .iter()
            .any(|request| request.title.as_deref() == Some("the follow-up")),
        "…and the accept is not lost either: {store:?}"
    );
}

/// GitHub #197 — the two-phase notification protocol, both halves.
///
/// A life that died between claiming a boundary and finishing it leaves a
/// `delivering` marker with no `notified` record: the completion is still
/// owed, so the next life delivers it — once. A life that died after
/// finishing leaves the turn in `notified_turns`, and nothing is redelivered.
/// Marking the requests answered up front would have suppressed the first
/// case; recording the claim only at the end would have duplicated the
/// second.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_delivery_a_previous_life_never_finished_is_redelivered_exactly_once() {
    for (finished, want_notes) in [(false, 1usize), (true, 0)] {
        let tmp = tempfile::TempDir::new().unwrap();
        let project_dir = tmp.path().to_path_buf();
        let gateway = delegation_gateway(&project_dir).await;
        let parent = {
            let mut gw = gateway.lock().await;
            gw.create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid
        };
        let child_sid = "s90";
        let turn_key = format!("{child_sid}-1");
        seed_answered_turn(&project_dir, child_sid, "x-1", "the verdict: ship it");
        let mut store = patele_harness::DelegationRequests::default();
        let mut request = patele_harness::DelegationRequest::accepted(
            &parent,
            patele_harness::NotifyMode::Final,
            Some("verdict".into()),
            TurnRouting::Queue,
            None,
        );
        request.state = patele_harness::RequestState::Executing;
        request.turn_id = Some("x-1".into());
        let request_id = request.request_id.clone();
        store.accept(request);
        // Exactly what phase (a) leaves on disk…
        store.begin_delivery(
            &crate::delegation::final_dedup_key(&turn_key),
            Some("x-1".into()),
            vec![request_id],
        );
        if finished {
            // …and what phase (c) turns it into.
            store.finish_delivery(&crate::delegation::final_dedup_key(&turn_key));
            store.record_notified(&turn_key);
            store.requests[0].state = patele_harness::RequestState::Answered;
            store.requests[0].notified = true;
        }
        Gateway::seed_delegation_store_for_test(
            &project_dir,
            &DelegationStoreClaim::for_test(child_sid),
            &store,
        )
        .unwrap();

        Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
        let mut notes = vec![];
        for _ in 0..150 {
            notes = patele_notification_turns(&project_dir, &parent);
            if notes.len() >= want_notes {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let notes = patele_notification_turns(&project_dir, &parent);
        assert_eq!(
            notes.len(),
            want_notes,
            "finished={finished}: an owed completion is delivered once, a \
             finished one never again: {notes:?}"
        );
        if want_notes > 0 {
            // A second reconcile has nothing left to owe.
            Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            assert_eq!(
                patele_notification_turns(&project_dir, &parent).len(),
                1,
                "the redelivery is recorded, so it does not repeat"
            );
            let store = patele_harness::read_delegation_requests(&project_dir, child_sid).unwrap();
            assert!(store.delivering.is_empty(), "{store:?}");
            assert!(
                store.notified_turns.iter().any(|turn| turn == &turn_key),
                "{store:?}"
            );
        }
    }
}

/// GitHub #197 — DURING delivery, the disk says the completion is owed, not
/// that it was answered.
///
/// This is the window a crash falls into. Marking the requests answered and
/// recording the dedup key up front closed it in the wrong direction: the
/// store said "delivered" while the parent had not been told, so a restart
/// skipped it and the completion was lost. Phase (a) writes a claim that
/// says "owed", and only phase (c) — after the parent turn is appended —
/// says "answered".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_delivery_the_store_says_owed_not_answered() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    // A parent whose resume is slow, so the delivery sits in phase (b)
    // long enough to read what a crash there would have found.
    let factory: crate::daemon::AdapterFactory = Arc::new(|vendor, _protocol| {
        Arc::new(
            FakeAdapter::new(vendor)
                .with_turn_boundary()
                .with_start_delay(std::time::Duration::from_millis(900)),
        ) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway = delegation_gateway_with_factory(&project_dir, factory).await;
    let (parent, child) = delegation_pair(&gateway).await;
    let request_id = {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the task".into()),
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        gw.bind_delegation_request_for_test(&DelegationStoreClaim::for_test(&child), &id, "x-1");
        // Released: the notification has to resume it, and that is slow.
        gw.sessions.remove(&parent);
        id
    };
    let delivering = {
        let gateway = Arc::clone(&gateway);
        let child = child.clone();
        tokio::spawn(async move {
            Gateway::deliver_delegation_signal_shared(
                gateway,
                crate::delegation::DelegationSignal {
                    child_sid: child.clone(),
                    turn_id: format!("{child}-1"),
                    exec_turn_id: Some("x-1".into()),
                    tail: "the answer".into(),
                    vendor: AgentVendor::Pi,
                    host: "local".into(),
                    boundary: true,
                    vendor_error: false,
                    interim_notes: 0,
                    covered_turns: vec![format!("{child}-1")],
                    context_pct: None,
                    turn: 1,
                    error_kind: None,
                    conclusion: None,
                    continuation: patele_harness::TurnContinuation::Settled,
                },
            )
            .await
        })
    };
    // Mid-flight: the claim is durable, the answer is not.
    let mut seen = None;
    for _ in 0..100 {
        let store = patele_harness::read_delegation_requests(&project_dir, &child);
        if store
            .as_ref()
            .is_some_and(|store| !store.delivering.is_empty())
        {
            seen = store;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let store = seen.expect("phase (a) writes a claim before anyone is woken");
    assert_eq!(store.delivering.len(), 1, "{store:?}");
    assert_eq!(
        store.delivering[0].request_ids,
        vec![request_id],
        "{store:?}"
    );
    assert!(
        store.notified_turns.is_empty(),
        "nothing is recorded as delivered until the parent has been told — a \
         crash here would otherwise lose the completion: {store:?}"
    );
    assert_eq!(
        store.requests[0].state,
        patele_harness::RequestState::Submitted,
        "the request is still owed: {store:?}"
    );

    delivering.await.expect("the delivery finishes");
    let store = patele_harness::read_delegation_requests(&project_dir, &child).unwrap();
    assert!(store.delivering.is_empty(), "{store:?}");
    assert_eq!(
        store.requests[0].state,
        patele_harness::RequestState::Answered,
        "{store:?}"
    );
    assert_eq!(patele_notification_turns(&project_dir, &parent).len(), 1);
}

/// GitHub #197 — a delivery claim that cannot be persisted notifies NOBODY.
/// Waking a parent on a claim no disk remembers is how one completion
/// became two after a restart; the completion stays owed instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_claim_that_cannot_be_persisted_notifies_nobody() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    {
        let mut gw = gateway.lock().await;
        let id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("the task".into()),
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts the request");
        gw.bind_delegation_request_for_test(&DelegationStoreClaim::for_test(&child), &id, "x-1");
    }
    let chat_dir = patele_harness::execution::turns_mirror::chat_dir(&project_dir, &child);
    let original = std::fs::metadata(&chat_dir).unwrap().permissions();
    std::fs::set_permissions(&chat_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        crate::delegation::DelegationSignal {
            child_sid: child.clone(),
            turn_id: format!("{child}-1"),
            exec_turn_id: Some("x-1".into()),
            tail: "the answer".into(),
            vendor: AgentVendor::Pi,
            host: "local".into(),
            boundary: true,
            vendor_error: false,
            interim_notes: 0,
            covered_turns: vec![format!("{child}-1")],
            context_pct: None,
            turn: 1,
            error_kind: None,
            conclusion: None,
            continuation: patele_harness::TurnContinuation::Settled,
        },
    )
    .await;
    std::fs::set_permissions(&chat_dir, original).unwrap();

    assert!(
        patele_notification_turns(&project_dir, &parent).is_empty(),
        "nobody is woken on a claim the disk never took"
    );
    let rows = gateway.lock().await.delegation_request_rows(&child, 10);
    assert_eq!(
        rows[0]["state"],
        serde_json::json!("submitted"),
        "the request stays exactly as it was, so a reconcile retries it: {rows:?}"
    );
    let store = patele_harness::read_delegation_requests(&project_dir, &child).unwrap();
    assert!(
        store.delivering.is_empty() && store.notified_turns.is_empty(),
        "an abandoned claim leaves nothing behind to skip on: {store:?}"
    );
}

/// One mirrored answer, as a previous daemon watched it land.
fn seed_answered_turn(project_dir: &std::path::Path, sid: &str, exec: &str, text: &str) {
    use patele_harness::execution::turns_mirror::{append_turn, TurnRecord};
    append_turn(
        project_dir,
        sid,
        &TurnRecord {
            exec_turn_id: Some(exec.into()),
            turn_id: format!("{sid}-1"),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: String::new(),
            assistant: text.into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();
}

/// GitHub #197 — a bind against a row that is no longer there is an ERROR
/// naming both sids, not a silent `Ok` that leaves the caller waiting for a
/// completion nothing can match.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binding_a_request_that_is_gone_names_what_is_missing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    let claim = Gateway::claim_delegation_store(&gateway, &child).await;
    let request_id = Gateway::accept_delegation_request_shared(
        Arc::clone(&gateway),
        &claim,
        &parent,
        patele_harness::NotifyMode::Final,
        Some("the task".into()),
        TurnRouting::Queue,
        None,
        GatewayDeadline::start(),
    )
    .await
    .unwrap()
    .expect("the child accepts the request");
    Gateway::drop_delegation_request_shared(Arc::clone(&gateway), &claim, &request_id).await;

    let error = Gateway::bind_delegation_request_shared(
        Arc::clone(&gateway),
        &claim,
        &request_id,
        &TurnReceipt::for_test("x-1", TurnDisposition::Queued),
    )
    .await
    .expect_err("a row that is not there cannot be bound");
    let text = format!("{error:#}");
    assert!(text.contains(&request_id), "{text}");
    assert!(text.contains(&child), "{text}");
}

/// GitHub #197 — a dispatch landing mid-delivery must not invalidate the
/// completion being delivered. The mirror's generation identifies the ENTRY;
/// appending a request keeps it, so the notifier's commit fence can no
/// longer abort AFTER the parent has been notified (which left the request
/// outstanding and the turn unrecorded, and a restart delivered it again).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepting_another_request_does_not_change_the_mirrors_identity() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    let mut gw = gateway.lock().await;
    for title in ["first", "second", "third"] {
        gw.accept_delegation_request(
            &DelegationStoreClaim::for_test(&child),
            &parent,
            patele_harness::NotifyMode::Final,
            Some(title.to_string()),
            TurnRouting::Queue,
            None,
        )
        .expect("the child accepts every request");
    }
    let generation = gw
        .delegation_mirror_generation(&child)
        .expect("the mirror exists");
    for title in ["fourth", "fifth"] {
        gw.accept_delegation_request(
            &DelegationStoreClaim::for_test(&child),
            &parent,
            patele_harness::NotifyMode::Brief,
            Some(title.to_string()),
            TurnRouting::Queue,
            None,
        )
        .expect("the child accepts every request");
    }
    assert_eq!(
        gw.delegation_mirror_generation(&child),
        Some(generation),
        "an append is not a replacement"
    );
}

/// GitHub #197 — a binding that could not be made durable is REPORTED, not
/// swallowed. This process may still resolve the request off its in-memory
/// mirror; no later life can, so the row reads `unknown` and carries the
/// error instead of a `queued` that a restart would not honour.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_binding_that_cannot_be_persisted_is_surfaced_as_unknown() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let (parent, child) = delegation_pair(&gateway).await;
    let claim = Gateway::claim_delegation_store(&gateway, &child).await;
    let request_id = Gateway::accept_delegation_request_shared(
        Arc::clone(&gateway),
        &claim,
        &parent,
        patele_harness::NotifyMode::Final,
        Some("the task".into()),
        TurnRouting::Queue,
        None,
        GatewayDeadline::start(),
    )
    .await
    .unwrap()
    .expect("the child accepts the request");

    // The chat dir refuses new files: the accept is on disk, the binding
    // cannot follow it there.
    let chat_dir = patele_harness::execution::turns_mirror::chat_dir(&project_dir, &child);
    let original = std::fs::metadata(&chat_dir).unwrap().permissions();
    std::fs::set_permissions(&chat_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let bound = Gateway::bind_delegation_request_shared(
        Arc::clone(&gateway),
        &claim,
        &request_id,
        &TurnReceipt::for_test("x-1", TurnDisposition::Queued),
    )
    .await;
    std::fs::set_permissions(&chat_dir, original).unwrap();
    drop(claim);

    let error = bound.expect_err("an unwritable binding is an error, not a shrug");
    assert!(
        format!("{error:#}").contains("storage write failed"),
        "{error:#}"
    );
    let rows = gateway.lock().await.delegation_request_rows(&child, 10);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["state"], serde_json::json!("unknown"), "{rows:?}");
    assert!(rows[0]["error"].is_string(), "{rows:?}");
    assert_eq!(
        rows[0]["delivery"]["executing"],
        serde_json::json!("unknown"),
        "{rows:?}"
    );
}

/// Count minimal completion notification turns delivered to `sid`.
fn patele_notification_turns(
    project_dir: &std::path::Path,
    sid: &str,
) -> Vec<patele_harness::execution::turns_mirror::TurnRecord> {
    patele_harness::execution::turns_mirror::read_all_turns(project_dir, sid)
        .unwrap_or_default()
        .into_iter()
        .filter(|turn| turn.user.contains(" done · ") || turn.user.contains(" FAILED ("))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_vendor_fatal_turn_is_explicitly_marked_for_parent() {
    const CAPACITY_ERROR: &str = "Selected model is at capacity. Please try a different model.";
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    // Single-vendor fork: parent and child share one vendor, so the
    // factory distinguishes them by assembly ORDER — the first session
    // assembled is the parent (healthy turn boundaries), and the
    // delegated child hits a fatal capacity turn.
    let assemblies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: crate::daemon::AdapterFactory = {
        let assemblies = Arc::clone(&assemblies);
        Arc::new(move |_vendor, _protocol| {
            let first = assemblies.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let fake = if first {
                FakeAdapter::new(AgentVendor::Pi).with_turn_boundary()
            } else {
                FakeAdapter::new(AgentVendor::Pi).with_turn_failure(CAPACITY_ERROR)
            };
            Arc::new(fake) as Arc<dyn HarnessAdapter + Send + Sync>
        })
    };
    let gateway = delegation_gateway_with_factory(&project_dir, factory).await;

    let (parent_sid, child_sid) = {
        let mut gw = gateway.lock().await;
        let parent = gw
            .create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        let child = gw
            .create_delegated_session(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
                SessionProtocol::StreamJson,
                "web-api".into(),
                SpawnTuning::default(),
                Some(DelegationParent {
                    sid: parent.clone(),
                    depth: 0,
                    role: String::new(),
                }),
                Some("capacity probe".into()),
            )
            .await
            .unwrap()
            .sid;
        gw.dispatch_for_test(
            &child,
            &parent,
            patele_harness::NotifyMode::Final,
            Some("capacity probe".into()),
            "run the task",
        )
        .await;
        (parent, child)
    };

    let mut notification = None;
    for _ in 0..200 {
        notification =
            patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &parent_sid)
                .unwrap_or_default()
                .into_iter()
                .find(|turn| turn.user.contains(CAPACITY_ERROR));
        if notification.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let notification = notification.expect("parent receives vendor-fatal notification");
    assert!(notification.user.contains(" FAILED (turn_failed) · "));
    assert!(notification.user.contains(CAPACITY_ERROR));

    let child_failure =
        patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &child_sid)
            .unwrap()
            .into_iter()
            .find(|turn| turn.assistant == CAPACITY_ERROR)
            .expect("vendor failure is durably mirrored in the child ledger");
    let child_failure = serde_json::to_value(child_failure).unwrap();
    assert_eq!(child_failure["outcome"], "failed");
    assert_eq!(child_failure["error_kind"], "turn_failed");
    assert_eq!(child_failure["error"], CAPACITY_ERROR);
}

/// v0.9.5 feedback fix (P0) — a legacy harness-shaped chatty child (several
/// mirrored assistant messages inside ONE vendor turn) must produce
/// exactly ONE notification for the default `final` watch: at the turn
/// boundary, explicitly marked idle, folding the interim count. Interim
/// signals must not notify; a replayed boundary must dedup.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_final_mode_notifies_once_per_turn_and_marks_idle() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;

    let (parent_sid, child_sid) = {
        let mut gw = gateway.lock().await;
        let parent = gw
            .create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        let child = gw
            .create_delegated_session(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
                SessionProtocol::StreamJson,
                "web-api".into(),
                SpawnTuning::default(),
                Some(DelegationParent {
                    sid: parent.clone(),
                    depth: 0,
                    role: String::new(),
                }),
                Some("long wave".into()),
            )
            .await
            .unwrap()
            .sid;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("long wave".into()),
                patele_harness::TurnRouting::Queue,
                None,
            )
            .expect("the child accepts a request");
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &request_id,
            &format!("{child}-4"),
        );
        (parent, child)
    };

    let interim = |n: u32| crate::delegation::DelegationSignal {
        child_sid: child_sid.clone(),
        turn_id: format!("{child_sid}-{n}"),
        exec_turn_id: Some(format!("{child_sid}-{n}")),
        tail: format!("narration checkpoint {n}"),
        vendor: AgentVendor::Pi,
        host: "local".into(),
        boundary: false,
        vendor_error: false,
        interim_notes: 0,
        covered_turns: vec![format!("{child_sid}-{n}")],
        context_pct: None,
        turn: n as u64,
        error_kind: None,
        conclusion: None,
        continuation: patele_harness::TurnContinuation::Settled,
    };
    // Three interim narration messages inside the running turn → silence.
    for n in 1..=3 {
        Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), interim(n)).await;
    }
    assert!(
        patele_notification_turns(&project_dir, &parent_sid).is_empty(),
        "interim narration must NOT wake a `final` watch"
    );

    // The vendor turn boundary → exactly one notification, marked idle.
    let boundary = crate::delegation::DelegationSignal {
        child_sid: child_sid.clone(),
        turn_id: format!("{child_sid}-4"),
        exec_turn_id: Some(format!("{child_sid}-4")),
        tail: "wave finished: 3 cards done".into(),
        vendor: AgentVendor::Pi,
        host: "local".into(),
        boundary: true,
        vendor_error: false,
        interim_notes: 3,
        covered_turns: (1..=4).map(|n| format!("{child_sid}-{n}")).collect(),
        context_pct: None,
        turn: 4,
        error_kind: None,
        conclusion: None,
        continuation: patele_harness::TurnContinuation::Settled,
    };
    Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), boundary.clone()).await;
    let notes = patele_notification_turns(&project_dir, &parent_sid);
    assert_eq!(notes.len(), 1, "exactly ONE notification per vendor turn");
    assert!(notes[0].user.starts_with(&format!("{child_sid} done · ")));
    assert!(notes[0].user.contains(" · turn 4"), "{}", notes[0].user);
    assert!(notes[0].user.contains("wave finished: 3 cards done"));

    // Replay (at-least-once upstream) → deduped, still one notification.
    Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), boundary).await;
    assert_eq!(
        patele_notification_turns(&project_dir, &parent_sid).len(),
        1,
        "boundary replay must dedup"
    );
}

/// v0.10.1 (issue #184) — the watch covers exactly the dispatched TASK.
/// The boundary that ends it SPENDS the watch (mirror + `delegation.json`),
/// so the child's next turn — its own conversation, with its own human —
/// never wakes the dispatcher again. Before this, one handoff dispatch to
/// an independent IM root replayed that root's every later answer into the
/// dispatcher for the rest of its life.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_watch_is_spent_by_the_dispatched_task_boundary() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;

    let (parent_sid, child_sid) = {
        let mut gw = gateway.lock().await;
        let parent = gw
            .create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        // A peer root, not a child: exactly the handoff shape from the bug.
        let peer = gw
            .create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&peer),
                &parent,
                patele_harness::NotifyMode::Final,
                Some("P0 handoff".into()),
                patele_harness::TurnRouting::Queue,
                None,
            )
            .expect("the peer accepts a request");
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&peer),
            &request_id,
            &format!("{peer}-1"),
        );
        (parent, peer)
    };

    let boundary = |n: u32, text: &str| crate::delegation::DelegationSignal {
        child_sid: child_sid.clone(),
        turn_id: format!("{child_sid}-{n}"),
        exec_turn_id: Some(format!("{child_sid}-{n}")),
        tail: text.to_string(),
        vendor: AgentVendor::Pi,
        host: "local".into(),
        boundary: true,
        vendor_error: false,
        interim_notes: 0,
        covered_turns: vec![format!("{child_sid}-{n}")],
        context_pct: None,
        turn: n as u64,
        error_kind: None,
        conclusion: None,
        continuation: patele_harness::TurnContinuation::Settled,
    };
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(1, "handoff accepted, P0 fixed"),
    )
    .await;
    assert_eq!(
        patele_notification_turns(&project_dir, &parent_sid).len(),
        1,
        "the dispatched task notifies once"
    );
    // Spent: nothing is outstanding, so the hot-path gate is off. The row
    // itself STAYS on disk, resolved — a parent that reads late still sees
    // what happened, and the durable `notified_turns` is what keeps a
    // restart reconcile from delivering this boundary a second time.
    let store = patele_harness::read_delegation_requests(&project_dir, &child_sid)
        .expect("the resolved request is kept");
    assert_eq!(store.outstanding().count(), 0, "the task is resolved");
    assert_eq!(
        store.requests[0].state,
        patele_harness::RequestState::Answered
    );
    assert_eq!(
        store.requests[0].answered_turn.as_deref(),
        Some(format!("{child_sid}-1").as_str()),
        "the request names the row that answered it"
    );
    assert!(
        !gateway
            .lock()
            .await
            .armed_delegation_watch_sids()
            .contains(&child_sid),
        "the task boundary closes the hot-path gate"
    );

    // The child keeps living its own life: later turns reach nobody.
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(2, "answer to its OWN human"),
    )
    .await;
    Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), boundary(3, "another one"))
        .await;
    assert_eq!(
        patele_notification_turns(&project_dir, &parent_sid).len(),
        1,
        "a spent watch never notifies again"
    );

    // A fresh dispatch re-arms — the mechanism is one-shot, not one-time.
    {
        let mut gw = gateway.lock().await;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child_sid),
                &parent_sid,
                patele_harness::NotifyMode::Final,
                None,
                patele_harness::TurnRouting::Queue,
                None,
            )
            .expect("the child accepts a second request");
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child_sid),
            &request_id,
            &format!("{child_sid}-4"),
        );
    }
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        boundary(4, "second task done"),
    )
    .await;
    assert_eq!(
        patele_notification_turns(&project_dir, &parent_sid).len(),
        2,
        "re-dispatch subscribes to the next task"
    );
}

/// A child that has gone quiet since its last task is COLD: idle release
/// takes its row out of the live map and leaves only `meta.json`. The
/// dispatch that follows resumes it, so arming the completion watch must
/// not require a live body — resolving live-only skipped the watch
/// silently, and the parent then waited forever for a completion nobody
/// was watching for (issue #7: measured on s1617's children s1639/s1621,
/// released 06:39Z/22:35Z, dispatched 07:59Z/07:36Z, boundaries at
/// 08:02Z/08:03Z reached nobody).
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_watch_arms_for_a_child_released_since_its_last_task() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;

    let (parent_sid, child_sid) = {
        let mut gw = gateway.lock().await;
        let parent = gw
            .create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        let child = gw
            .create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        // Exactly what an idle release does: the body goes, the ledger row
        // on disk stays, and the sid stays resumable.
        gw.sessions.remove(&child);
        (parent, child)
    };
    assert!(
        !gateway.lock().await.is_session_live(&child_sid),
        "fixture: the child is cold before the dispatch"
    );

    let claim = Gateway::claim_delegation_store(&gateway, &child_sid).await;
    let armed = Gateway::accept_delegation_request_shared(
        Arc::clone(&gateway),
        &claim,
        &parent_sid,
        patele_harness::NotifyMode::Final,
        Some("cold follow-up".into()),
        patele_harness::TurnRouting::Queue,
        None,
        GatewayDeadline::start(),
    )
    .await
    .unwrap();
    let armed_request = armed.clone().expect("a cold child still gets a request");
    Gateway::bind_delegation_request_shared(
        Arc::clone(&gateway),
        &claim,
        &armed_request,
        &TurnReceipt::for_test("turn-cold", TurnDisposition::Started),
    )
    .await
    .expect("the binding is durable");
    drop(claim);
    assert!(
        patele_harness::read_delegation_requests(&project_dir, &child_sid).is_some(),
        "delegation.json is durable, so a restart reconcile can still deliver"
    );
    assert!(
        gateway
            .lock()
            .await
            .armed_delegation_watch_sids()
            .contains(&child_sid),
        "the hot-path mirror is armed too"
    );

    // The resumed child finishes the task: the parent hears about it.
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        crate::delegation::DelegationSignal {
            child_sid: child_sid.clone(),
            turn_id: format!("{child_sid}-1"),
            exec_turn_id: Some("turn-cold".into()),
            tail: "cold child answered".into(),
            vendor: AgentVendor::Pi,
            host: "local".into(),
            boundary: true,
            vendor_error: false,
            interim_notes: 0,
            covered_turns: vec![format!("{child_sid}-1")],
            context_pct: None,
            turn: 1,
            error_kind: None,
            conclusion: None,
            continuation: patele_harness::TurnContinuation::Settled,
        },
    )
    .await;
    assert_eq!(
        patele_notification_turns(&project_dir, &parent_sid).len(),
        1,
        "the completion of a cold-resumed child reaches its parent"
    );

    // An id with neither a live body nor a `meta.json` arms nothing — the
    // `false` that `dispatch_task` turns into a hard error rather than a
    // dispatch whose answer can never be delivered.
    let unknown_claim = Gateway::claim_delegation_store(&gateway, "s999999").await;
    let unknown = Gateway::accept_delegation_request_shared(
        Arc::clone(&gateway),
        &unknown_claim,
        &parent_sid,
        patele_harness::NotifyMode::Final,
        None,
        patele_harness::TurnRouting::Queue,
        None,
        GatewayDeadline::start(),
    )
    .await
    .unwrap();
    assert!(unknown.is_none(), "an unknown sid can never be watched");
}

/// A durable request store as a previous daemon would have left it: one
/// outstanding request, bound to the execution turn that produced the
/// answer on disk. That binding is what a restart reconcile resolves by.
fn test_delegation_store(
    parent_sid: &str,
    notify: patele_harness::NotifyMode,
    title: Option<String>,
    exec_turn_id: Option<String>,
) -> patele_harness::DelegationRequests {
    let mut store = patele_harness::DelegationRequests::default();
    let mut request = patele_harness::DelegationRequest::accepted(
        parent_sid,
        notify,
        title,
        patele_harness::TurnRouting::Queue,
        None,
    );
    request.state = match exec_turn_id {
        // Bound to the turn that produced the answer on disk: the reconcile
        // resolves it by IDENTITY.
        Some(_) => patele_harness::RequestState::Executing,
        // Delivered to a channel that records no execution identity: the
        // reconcile can only resolve requests never observed executing.
        None => patele_harness::RequestState::Submitted,
    };
    request.turn_id = exec_turn_id;
    store.accept(request);
    store
}

/// Mid-turn narration stays ledger-only whatever the mode; only the idle
/// boundary wakes the parent. `off` still records completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_narration_and_off_modes() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;

    let (parent_sid, child_sid) = {
        let mut gw = gateway.lock().await;
        let parent = gw
            .create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        let child = gw
            .create_delegated_session(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
                SessionProtocol::StreamJson,
                "web-api".into(),
                SpawnTuning::default(),
                Some(DelegationParent {
                    sid: parent.clone(),
                    depth: 0,
                    role: String::new(),
                }),
                None,
            )
            .await
            .unwrap()
            .sid;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Final,
                None,
                patele_harness::TurnRouting::Queue,
                None,
            )
            .expect("the child accepts a request");
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &request_id,
            &format!("{child}-2"),
        );
        (parent, child)
    };

    let signal = |n: u32, boundary: bool| crate::delegation::DelegationSignal {
        child_sid: child_sid.clone(),
        turn_id: format!("{child_sid}-{n}"),
        exec_turn_id: Some(format!("{child_sid}-{n}")),
        tail: format!("message {n}"),
        vendor: AgentVendor::Pi,
        host: "local".into(),
        boundary,
        vendor_error: false,
        interim_notes: if boundary { n as usize - 1 } else { 0 },
        covered_turns: vec![format!("{child_sid}-{n}")],
        context_pct: None,
        turn: n as u64,
        error_kind: None,
        conclusion: None,
        continuation: patele_harness::TurnContinuation::Settled,
    };
    Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), signal(1, false)).await;
    Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), signal(2, false)).await;
    let mut boundary = signal(2, true);
    boundary.interim_notes = 1;
    Gateway::deliver_delegation_signal_shared(Arc::clone(&gateway), boundary).await;
    let notes = patele_notification_turns(&project_dir, &parent_sid);
    assert_eq!(notes.len(), 1, "mid-turn narration remains ledger-only");
    assert!(notes[0].user.starts_with(&format!("{child_sid} done · ")));
    assert!(notes[0].user.contains(" · turn 2"), "{}", notes[0].user);

    // `off` mode: nothing notifies, but the boundary still lands
    // delegation_completed in progress.jsonl.
    let (parent2, child2) = {
        let mut gw = gateway.lock().await;
        let parent = gw
            .create_session_api(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        let child = gw
            .create_delegated_session(
                "alpha".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
                SessionProtocol::StreamJson,
                "web-api".into(),
                SpawnTuning::default(),
                Some(DelegationParent {
                    sid: parent.clone(),
                    depth: 0,
                    role: String::new(),
                }),
                None,
            )
            .await
            .unwrap()
            .sid;
        let request_id = gw
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(&child),
                &parent,
                patele_harness::NotifyMode::Off,
                None,
                patele_harness::TurnRouting::Queue,
                None,
            )
            .expect("the child accepts a request");
        gw.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(&child),
            &request_id,
            &format!("{child}-1"),
        );
        (parent, child)
    };
    Gateway::deliver_delegation_signal_shared(
        Arc::clone(&gateway),
        crate::delegation::DelegationSignal {
            child_sid: child2.clone(),
            turn_id: format!("{child2}-1"),
            exec_turn_id: Some(format!("{child2}-1")),
            tail: "done".into(),
            vendor: AgentVendor::Pi,
            host: "local".into(),
            boundary: true,
            vendor_error: false,
            interim_notes: 0,
            covered_turns: vec![format!("{child2}-1")],
            context_pct: None,
            turn: 1,
            error_kind: None,
            conclusion: None,
            continuation: patele_harness::TurnContinuation::Settled,
        },
    )
    .await;
    assert!(
        patele_notification_turns(&project_dir, &parent2).is_empty(),
        "off-mode must never notify"
    );
}

/// Spawn a pi child in `alpha` under `parent` (test helper — a named fn
/// so the borrowed future's lifetime is well-formed, unlike an async closure).
async fn spawn_child(gw: &mut Gateway, parent: DelegationParent) -> Result<CreateSessionOutcome> {
    gw.create_delegated_session(
        "alpha".into(),
        String::new(),
        AgentVendor::Pi,
        PermissionMode::Skip,
        SessionProtocol::StreamJson,
        "web-api".into(),
        SpawnTuning::default(),
        Some(parent),
        None,
    )
    .await
}

/// Each count guardrail (depth / children / delegated) rejects one spawn
/// with a readable error AND emits a `delegation_denied{reason}` event.
#[tokio::test]
async fn delegation_count_guardrails_deny_and_emit_events() {
    let tmp = tempfile::TempDir::new().unwrap();
    let patele_root = tmp.path().join(".patele");
    let projects_root = tmp.path().join("projects");
    let project_dir = projects_root.join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::create_dir_all(patele_root.join("state")).unwrap();
    let paths = patele_core::PatelePaths {
        root: patele_root.clone(),
        projects_root: projects_root.clone(),
    };
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gw = Gateway::new(fake, "alpha", &project_dir);
    gw.enable_project_creation(paths.clone());
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(etx);
    tokio::spawn(async move { while erx.recv().await.is_some() {} });

    let mk = |depth: u32| DelegationParent {
        sid: "sPARENT".into(),
        depth,
        role: String::new(),
    };

    // depth: parent at depth 1 → child depth 2 > max_depth 1.
    gw.set_delegation_config(patele_core::DelegationConfig {
        max_depth: 1,
        max_children: 99,
        max_delegated: 99,
    });
    let e = spawn_child(&mut gw, mk(1)).await.unwrap_err();
    assert!(e.to_string().contains("depth"), "depth: {e}");

    // children: a real parent with 1 child → 2nd child denied.
    gw.set_delegation_config(patele_core::DelegationConfig {
        max_depth: 9,
        max_children: 1,
        max_delegated: 99,
    });
    let parent = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let pctx = DelegationParent {
        sid: parent.clone(),
        depth: 0,
        role: String::new(),
    };
    spawn_child(&mut gw, pctx.clone()).await.unwrap(); // 1st child ok
    let e2 = spawn_child(&mut gw, pctx.clone()).await.unwrap_err();
    assert!(
        e2.to_string().contains("fan-out"),
        "children (fan-out): {e2}"
    );

    // delegated: 1 delegated child now lives → ceiling 1 → next denied.
    gw.set_delegation_config(patele_core::DelegationConfig {
        max_depth: 9,
        max_children: 9,
        max_delegated: 1,
    });
    let parent2 = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let e3 = spawn_child(
        &mut gw,
        DelegationParent {
            sid: parent2,
            depth: 0,
            role: String::new(),
        },
    )
    .await
    .unwrap_err();
    assert!(e3.to_string().contains("ceiling"), "delegated: {e3}");

    // All three emitted a `delegation_denied` with the right reason.
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    let events = patele_core::progress::read_all_events(&paths.progress_jsonl("alpha")).unwrap();
    let reasons: Vec<&str> = events
        .iter()
        .filter(|e| e.get("event").and_then(|v| v.as_str()) == Some("delegation_denied"))
        .filter_map(|e| e.get("reason").and_then(|v| v.as_str()))
        .collect();
    assert!(reasons.contains(&"depth"), "reasons: {reasons:?}");
    assert!(reasons.contains(&"children"), "reasons: {reasons:?}");
    assert!(reasons.contains(&"delegated"), "reasons: {reasons:?}");
}

/// The Ambient budget gate denies a spawn when the vendor's 24h project
/// cost has reached its cap (a `0.0` cap = no spend allowed) + emits
/// `delegation_denied{reason:"budget"}`.
#[tokio::test]
async fn delegation_budget_gate_denies_and_emits() {
    let tmp = tempfile::TempDir::new().unwrap();
    let patele_root = tmp.path().join(".patele");
    let projects_root = tmp.path().join("projects");
    let project_dir = projects_root.join("alpha");
    std::fs::create_dir_all(project_dir.join(".patele")).unwrap();
    std::fs::create_dir_all(patele_root.join("state")).unwrap();
    // A zero pi cap → any cost (incl. 0) is "reached" → deny.
    std::fs::write(
        project_dir.join(".patele").join("workflow.yaml"),
        "budgets_v060:\n  pi:\n    max_cost_usd_per_24h: 0.0\n",
    )
    .unwrap();
    let paths = patele_core::PatelePaths {
        root: patele_root.clone(),
        projects_root: projects_root.clone(),
    };
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gw = Gateway::new(fake, "alpha", &project_dir);
    gw.enable_project_creation(paths.clone());
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(etx);
    tokio::spawn(async move { while erx.recv().await.is_some() {} });

    let e = gw
        .create_delegated_session(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: "sP".into(),
                depth: 0,
                role: String::new(),
            }),
            None,
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("budget"), "budget: {e}");
    // The ledger append runs off the caller's thread, so WATCH for the row
    // instead of sleeping a guessed amount: a fixed 25 ms was long enough
    // on an idle machine and not on a busy one.
    let denied = |events: &[serde_json::Value]| {
        events.iter().any(|e| {
            e.get("event").and_then(|v| v.as_str()) == Some("delegation_denied")
                && e.get("reason").and_then(|v| v.as_str()) == Some("budget")
        })
    };
    let mut events = vec![];
    for _ in 0..200 {
        events = patele_core::progress::read_all_events(&paths.progress_jsonl("alpha")).unwrap();
        if denied(&events) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(denied(&events), "{events:#?}");
}

/// issue #196 — the durable row carries the turn's conclusion, so a
/// notification rebuilt after a restart cuts exactly like the live one:
/// a `brief` watch over a long narrated turn wakes the parent with the
/// child's receipt, not the head of "Reading the tests…".
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_reconcile_excerpt_is_the_childs_conclusion() {
    use patele_harness::execution::turns_mirror::{append_turn, read_all_turns, TurnRecord};
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = "s908";
    let narration = (1..=5)
        .map(|n| format!("Narration block {n}: {}", "reading the tests… ".repeat(6)))
        .collect::<Vec<_>>()
        .join("\n\n");
    let receipt = "READY for review · GOV-1 @ 20d2dc48c · checks GREEN · risk none";
    append_turn(
        &project_dir,
        child_sid,
        &TurnRecord {
            exec_turn_id: Some(format!("{child_sid}-1")),
            turn_id: format!("{child_sid}-1"),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: String::new(),
            assistant: format!("{narration}\n\n{receipt}"),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: Some(receipt.to_string()),
            continues_exec_turn: None,
        },
    )
    .unwrap();
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &test_delegation_store(
            &parent_sid,
            patele_harness::NotifyMode::Brief,
            Some("gov".into()),
            Some(format!("{child_sid}-1")),
        ),
    )
    .unwrap();

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    let mut notification = None;
    for _ in 0..200 {
        notification = read_all_turns(&project_dir, &parent_sid)
            .unwrap_or_default()
            .into_iter()
            .find(|turn| turn.user.starts_with(&format!("{child_sid} done · ")));
        if notification.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let text = notification
        .expect("reconcile delivers the notification")
        .user;
    let (_header, excerpt) = text.split_once('\n').unwrap();
    assert!(
        excerpt.chars().count() <= crate::delegation::BRIEF_NOTIFICATION_ANSWER_MAX_CHARS,
        "{excerpt}"
    );
    assert!(
        excerpt.ends_with(receipt),
        "the receipt rides whole: {excerpt}"
    );
    assert!(!excerpt.contains("Narration block 1"), "{excerpt}");
    assert!(
        excerpt.starts_with("…[+")
            && excerpt.contains(&format!(
                "agent_read{{sid:{child_sid},turn:{child_sid}-1,max_chars:"
            )),
        "{excerpt}"
    );
}

/// A gateway behind an `Arc` with one live session, a delegation request
/// bound to the turn it has in flight, and persistence on — the shape every
/// stop-settlement test needs.
async fn stoppable_session_with_a_bound_request(
    project_dir: &std::path::Path,
) -> (Arc<tokio::sync::Mutex<Gateway>>, String, String) {
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake, "alpha", project_dir);
    gateway.enable_persistence(project_dir).unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    // A turn in flight (no event sink here, so no pump clears it).
    let exec_turn = gateway
        .submit_to_sid("s1", "the migration".into())
        .await
        .unwrap();
    let claim = DelegationStoreClaim::for_test("s1");
    let request_id = gateway
        .accept_delegation_request(
            &claim,
            "s9",
            patele_harness::NotifyMode::Final,
            Some("migration".into()),
            TurnRouting::Inject,
            None,
        )
        .expect("the child accepts a request");
    gateway.bind_delegation_request_for_test(&claim, &request_id, &exec_turn);
    // Observed running: the state the pump leaves a bound request in once
    // the turn it belongs to has opened.
    gateway
        .delegations
        .get_mut("s1")
        .unwrap()
        .store
        .get_mut(&request_id)
        .unwrap()
        .state = patele_harness::RequestState::Executing;
    let store = gateway.delegations.get("s1").unwrap().store.clone();
    Gateway::seed_delegation_store_for_test(project_dir, &claim, &store).unwrap();
    (
        Arc::new(tokio::sync::Mutex::new(gateway)),
        request_id,
        exec_turn,
    )
}

fn request_state_on_disk(
    project_dir: &std::path::Path,
    sid: &str,
    request_id: &str,
) -> Option<patele_harness::RequestState> {
    patele_harness::read_delegation_requests(project_dir, sid)?
        .get(request_id)
        .map(|request| request.state)
}

/// GitHub #198 — a chain of vendor continuations is not a way to become
/// unstoppable. A request that has already ridden two boundaries the vendor
/// woke itself out of settles like any other when the user says stop: the
/// cut turn leaves its `interrupted` record, the request goes terminal on
/// disk, and the trail of what it lived through is still readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_stop_settles_a_request_that_is_mid_vendor_continuation() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let (gateway, request_id, exec_turn) =
        stoppable_session_with_a_bound_request(&project_dir).await;
    // Two boundaries the vendor said it would be back from.
    {
        let mut gw = gateway.lock().await;
        let claim = DelegationStoreClaim::for_test("s1");
        // The first one is on a turn the request has since moved off, so
        // it is written straight onto the record; the second is the one it
        // is bound to now, through the production path.
        gw.delegations
            .get_mut("s1")
            .unwrap()
            .store
            .get_mut(&request_id)
            .unwrap()
            .note_progress("x-earlier-continuation");
        assert!(gw.note_delegation_progress(&claim, &exec_turn));
        let store = gw.delegations.get("s1").unwrap().store.clone();
        Gateway::seed_delegation_store_for_test(&project_dir, &claim, &store).unwrap();
    }

    let outcome = Gateway::stop_session_shared(&gateway, "s1")
        .await
        .expect("the child stops");
    assert_eq!(outcome.settle_error, None, "{outcome:?}");
    assert_eq!(
        request_state_on_disk(&project_dir, "s1", &request_id),
        Some(patele_harness::RequestState::Interrupted),
        "a stop settles a mid-continuation request like any other"
    );
    let store = patele_harness::read_delegation_requests(&project_dir, "s1").unwrap();
    let request = store.get(&request_id).expect("the request record survives");
    assert_eq!(
        request.progress.len(),
        2,
        "what it lived through is still readable: {request:?}"
    );
    let rows = patele_harness::execution::turns_mirror::read_all_turns(&project_dir, "s1").unwrap();
    assert!(
        rows.iter()
            .any(|row| row.outcome.as_deref() == Some(INTERRUPTED_OUTCOME)),
        "the cut turn still leaves its record: {rows:?}"
    );
}

/// GitHub #197 (G), checker — `agent_read`'s in-flight read must not ask
/// the adapter while it holds the one global gateway mutex.
///
/// It used to: the read resolved the session and the partial in a single
/// hold, on the belief that the partial was "a cheap in-memory peek". On
/// the ACP path it was not — the tail was rendered by scanning and copying
/// everything the turn had said — so a talkative child put every route in
/// the daemon behind a copy that grew all turn. Both halves are fixed; this
/// pins the one that no amount of adapter discipline can guarantee.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_in_flight_read_asks_the_adapter_with_the_gateway_lock_free() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(
        Arc::clone(&fake) as Arc<dyn HarnessAdapter + Send + Sync>,
        "alpha",
        tmp.path(),
    );
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    // A turn in flight: no event sink here, so no pump ever clears it.
    let exec_turn = gateway
        .submit_to_sid("s1", "the migration".into())
        .await
        .unwrap();
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    fake.watch_gateway_lock(&gateway);

    let seen = Gateway::in_flight_turn_shared(&gateway, "s1")
        .await
        .expect("a turn is in flight");
    assert_eq!(seen.exec_turn_id, exec_turn);
    assert_eq!(seen.narration, InterruptedNarration::Recorded);
    assert!(
        fake.lock_was_free(),
        "the adapter was called while the gateway mutex was held"
    );
}

/// GitHub #197 (E) — the shared stop door settles the child ON DISK, not only
/// in memory.
///
/// It cannot run inside `&mut Gateway` (the child's single-flight claim is
/// taken before the gateway lock), so its settlement would otherwise never
/// reach `delegation.json`: after a restart the request read `executing` on a
/// session whose process had been gone for hours. `agent_stop` still uses this
/// internal door.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn shared_stop_settles_the_child_on_disk_not_only_in_memory() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let (gateway, request_id, exec_turn) =
        stoppable_session_with_a_bound_request(&project_dir).await;
    assert_eq!(
        request_state_on_disk(&project_dir, "s1", &request_id),
        Some(patele_harness::RequestState::Executing),
        "the fixture starts from an executing request"
    );

    let outcome = Gateway::stop_session_shared(&gateway, "s1").await.unwrap();
    assert!(
        outcome.interrupted.is_some(),
        "the shared stop reports what it cut short: {outcome:?}"
    );
    assert_eq!(outcome.settle_error, None, "{outcome:?}");

    // THE point: durable, under the child's claim, before the return.
    assert_eq!(
        request_state_on_disk(&project_dir, "s1", &request_id),
        Some(patele_harness::RequestState::Interrupted),
        "the shared stop must settle the child on disk"
    );
    let rows = patele_harness::execution::turns_mirror::read_all_turns(&project_dir, "s1").unwrap();
    let record = rows
        .iter()
        .find(|row| row.outcome.as_deref() == Some(INTERRUPTED_OUTCOME))
        .expect("the cut turn leaves a record");
    assert_eq!(record.exec_turn_id.as_deref(), Some(exec_turn.as_str()));
    assert_eq!(record.error_kind.as_deref(), Some("stopped"));
    assert_eq!(record.assistant, "fake: half a migration");
}

/// GitHub #197 (E) — a settlement that could not be written is REPORTED.
/// `stopped:true` for a write that failed is a receipt for something that
/// did not happen.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_settlement_that_cannot_be_written_is_reported_not_swallowed() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let (gateway, _request_id, _exec) = stoppable_session_with_a_bound_request(&project_dir).await;
    // A directory where the transcript's file belongs: every append fails,
    // deterministically and without depending on file permissions.
    let turns = patele_harness::execution::turns_mirror::turns_jsonl_path(&project_dir, "s1");
    std::fs::remove_file(&turns).ok();
    std::fs::create_dir_all(&turns).unwrap();

    let outcome = Gateway::stop_session_shared(&gateway, "s1").await.unwrap();
    assert!(
        outcome
            .settle_error
            .as_deref()
            .is_some_and(|error| error.contains("interrupted record not written")),
        "{outcome:?}"
    );
    assert!(
        !gateway.lock().await.is_session_live("s1"),
        "the PROCESS still stopped; only the record of it failed"
    );
}

/// GitHub #197 (E) — an idle release is NOT a stop. Nothing is settled, the
/// queue files stay on disk, and a reader can still see that its task is
/// waiting rather than lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn an_idle_release_keeps_every_request_and_says_where_its_line_is() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake, "alpha", &project_dir);
    gateway.enable_persistence(&project_dir).unwrap();
    gateway.set_sessions_config(patele_core::SessionsConfig {
        idle_release_secs: 1,
        ..Default::default()
    });
    gateway
        .handle_text("mock", "chat-1", "alice", "hello")
        .await
        .unwrap();
    let claim = DelegationStoreClaim::for_test("s1");
    let request_id = gateway
        .accept_delegation_request(
            &claim,
            "s9",
            patele_harness::NotifyMode::Final,
            Some("queued task".into()),
            TurnRouting::Queue,
            None,
        )
        .unwrap();
    gateway.bind_delegation_request_for_test(&claim, &request_id, "parked-turn-1");
    // The request's own record on disk: a queued task a release must not
    // settle.
    gateway
        .delegations
        .get_mut("s1")
        .unwrap()
        .store
        .get_mut(&request_id)
        .unwrap()
        .state = patele_harness::RequestState::Queued;
    let store = gateway.delegations.get("s1").unwrap().store.clone();
    Gateway::seed_delegation_store_for_test(&project_dir, &claim, &store).unwrap();
    // patele's own FIFO: the line survives the submit call under the
    // request it belongs to, which is what makes it provably retained.
    let chat_dir = patele_harness::execution::turns_mirror::chat_dir(&project_dir, "s1");
    crate::pending_turns::enqueue_pending_turn(
        &project_dir,
        "s1",
        "do not open a public port",
        None,
        false,
        crate::pending_turns::PendingIntent {
            internal: true,
            routing: patele_harness::TurnRouting::Queue,
        },
        Some(request_id.clone()),
    )
    .unwrap();
    *gateway
        .sessions
        .get("s1")
        .unwrap()
        .turn_started_at
        .lock()
        .unwrap() = None;
    gateway.backdate_residency_for_tests("s1", std::time::Duration::from_secs(600));
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    assert_eq!(Gateway::idle_release_tick(&gateway).await, vec!["s1"]);

    let guard = gateway.lock().await;
    assert_eq!(
        request_state_on_disk(&project_dir, "s1", &request_id),
        Some(patele_harness::RequestState::Queued),
        "a release settles nothing: the request is still waiting"
    );
    let rows = guard.delegation_request_rows("s1", 10);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["state"], serde_json::json!("queued"), "{rows:?}");
    assert_eq!(
        rows[0]["retained_in"],
        serde_json::json!("pending_turns.jsonl"),
        "a reader must be able to see WHERE its task is waiting: {rows:?}"
    );
    assert!(
        chat_dir.join("pending_turns.jsonl").exists(),
        "the queue file is retained across a release"
    );
}

/// GitHub #197 (E) — a body that is already gone settles its bound requests
/// as a CUT (`body_exited`), never as a completion. patele held no adapter
/// for it, so the narration is honestly `unknown` rather than an empty
/// string that reads as silence.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_body_that_exited_settles_as_interrupted_never_as_a_completion() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::default());
    let mut gateway = Gateway::new(fake, "alpha", &project_dir);
    gateway.enable_persistence(&project_dir).unwrap();
    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi cto")
        .await
        .unwrap();
    let claim = DelegationStoreClaim::for_test("s1");
    let request_id = gateway
        .accept_delegation_request(
            &claim,
            "s9",
            patele_harness::NotifyMode::Final,
            Some("the long job".into()),
            TurnRouting::Inject,
            None,
        )
        .unwrap();
    gateway.bind_delegation_request_for_test(&claim, &request_id, "exec-1");
    {
        // Observed executing, then the body went away — the state a
        // detached body from before a daemon restart is found in.
        let mirror = gateway.delegations.get_mut("s1").unwrap();
        mirror.store.get_mut(&request_id).unwrap().state = patele_harness::RequestState::Executing;
    }
    gateway.sessions.remove("s1");
    gateway.detached.insert(
        "s1".to_string(),
        DetachedBody {
            sid: "s1".to_string(),
            slug: "alpha".to_string(),
            cwd: project_dir.clone(),
            body: patele_harness::execution::session_body::SessionBody {
                // pid 0 is nobody: `terminate` finds nothing to signal and
                // returns cleanly, which is the "already gone" case here.
                pid: 0,
                fingerprint: String::new(),
                adapter: "fake".to_string(),
                recorded_at: chrono::Utc::now().to_rfc3339(),
            },
            since: chrono::Utc::now(),
            reason: "test",
            ending: None,
        },
    );

    let outcome = gateway.stop_session_detached("s1").await.unwrap();
    let cut = outcome.interrupted.expect("the exited body cut a turn");
    assert_eq!(cut.reason, InterruptedReason::BodyExited);
    assert_eq!(cut.exec_turn_id, "exec-1");
    assert_eq!(cut.narration, InterruptedNarration::Unknown);
    assert_eq!(cut.request_ids, vec![request_id.clone()]);
    let rows = patele_harness::execution::turns_mirror::read_all_turns(&project_dir, "s1").unwrap();
    let record = rows
        .iter()
        .find(|row| row.exec_turn_id.as_deref() == Some("exec-1"))
        .expect("the exited body's turn leaves a record");
    assert_eq!(record.outcome.as_deref(), Some(INTERRUPTED_OUTCOME));
    assert_eq!(record.error_kind.as_deref(), Some("body_exited"));
    assert!(record.assistant.is_empty(), "{record:?}");
}

/// GitHub #197 (E) — a restart reconcile must NEVER promote the record of
/// an interrupted turn into a completion notification.
///
/// The record an explicit stop writes carries narration, so on disk it
/// looks exactly like a turn that answered something. Reporting it as
/// `done` would tell a parent its task finished BECAUSE the child was
/// killed. Two guards, both proved here: the row says `interrupted`, and
/// the request bound to it is terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn an_interrupted_turn_is_never_reconciled_into_a_completion() {
    use patele_harness::execution::turns_mirror::{append_turn, read_all_turns, TurnRecord};
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = "s98";
    let exec = format!("{child_sid}-1");
    append_turn(
        &project_dir,
        child_sid,
        &TurnRecord {
            exec_turn_id: Some(exec.clone()),
            turn_id: format!("interrupted:{exec}"),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: String::new(),
            // Narration, exactly as a stop records it — this is what a
            // reconcile that only checked `assistant` would have shipped.
            assistant: "I was halfway through the migration".into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: Some(INTERRUPTED_OUTCOME.to_string()),
            error_kind: Some("stopped".into()),
            error: Some("s98 was stopped while this turn was running.".into()),
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();
    // The request is still OUTSTANDING and bound to that turn — the state
    // in which the row is the only thing standing between the parent and a
    // false completion.
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &test_delegation_store(
            &parent_sid,
            patele_harness::NotifyMode::Final,
            Some("migration".into()),
            Some(exec.clone()),
        ),
    )
    .unwrap();

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let woken: Vec<String> = read_all_turns(&project_dir, &parent_sid)
        .unwrap_or_default()
        .into_iter()
        .map(|turn| turn.user)
        .filter(|user| user.contains(child_sid))
        .collect();
    assert!(
        woken.is_empty(),
        "an interrupted turn woke the parent as if it had answered: {woken:?}"
    );
}

/// Chaos: a durable watch + a completed child turn on disk, loaded by a
/// FRESH gateway (daemon-restart), delivers the missed notification EXACTLY
/// once; a second reconcile over the same state delivers none.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_reconcile_delivers_missed_notification_exactly_once() {
    use patele_harness::execution::turns_mirror::{append_turn, read_all_turns, TurnRecord};
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;

    // A live parent to receive the notification.
    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    // Simulate a child that completed a turn while the daemon was down: its
    // turns.jsonl has one assistant turn + an armed, un-notified watch.
    let child_sid = "s99";
    append_turn(
        &project_dir,
        child_sid,
        &TurnRecord {
            exec_turn_id: Some(format!("{child_sid}-1")),
            turn_id: format!("{child_sid}-1"),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: String::new(),
            assistant: "the research is done".into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &test_delegation_store(
            &parent_sid,
            patele_harness::NotifyMode::Final,
            Some("research".into()),
            Some(format!("{child_sid}-1")),
        ),
    )
    .unwrap();

    // Reconcile #1 delivers the missed notification.
    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    // Count the DELIVERED notifications = the mirrored USER turns (the
    // parent's own echo of it is a separate assistant turn — don't
    // double-count one notification).
    let count_notifications = |dir: &std::path::Path, psid: &str| {
        read_all_turns(dir, psid)
            .unwrap_or_default()
            .into_iter()
            .filter(|turn| turn.user.contains(" done · "))
            .count()
    };
    let mut delivered = 0;
    for _ in 0..200 {
        delivered = count_notifications(&project_dir, &parent_sid);
        if delivered >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        delivered, 1,
        "reconcile delivers the missed notification once"
    );

    // Reconcile #2 delivers nothing new (deduped by notified_turns).
    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        count_notifications(&project_dir, &parent_sid),
        1,
        "a second reconcile is a no-op (exactly-once)"
    );
}

/// F-GOV-233 — the silent turn's closing row is what a restart settles its
/// request by: a child that ended a turn WITHOUT any text while the daemon
/// was down still answers the request bound to it, with "(no reply)",
/// instead of leaving it `executing` for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_restart_settles_a_request_whose_turn_said_nothing() {
    use patele_harness::execution::turns_mirror::{append_turn, read_all_turns, TurnRecord};
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;
    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = "s98";
    append_turn(
        &project_dir,
        child_sid,
        &TurnRecord {
            exec_turn_id: Some("exec-silent".into()),
            turn_id: format!("{child_sid}-5"),
            ts: chrono::Utc::now(),
            vendor: "pi".into(),
            role: String::new(),
            user: String::new(),
            assistant: String::new(),
            usage: serde_json::Value::Null,
            status: Some(patele_harness::TurnStatus {
                model: None,
                context: None,
                turn: 2,
                cost_usd: None,
                tokens_total: None,
            }),
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &test_delegation_store(
            &parent_sid,
            patele_harness::NotifyMode::Brief,
            Some("no reply needed".into()),
            Some("exec-silent".into()),
        ),
    )
    .unwrap();

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    let mut note = None;
    for _ in 0..200 {
        note = read_all_turns(&project_dir, &parent_sid)
            .unwrap_or_default()
            .into_iter()
            .find(|turn| turn.user.contains(" done · "));
        if note.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let note = note.expect("the silent turn's request is settled after a restart");
    assert!(note.user.contains("(no reply)"), "{}", note.user);
    let store = patele_harness::read_delegation_requests(&project_dir, child_sid).unwrap();
    assert!(
        store.outstanding().next().is_none(),
        "nothing is left executing: {store:?}"
    );
}

/// v0.9.5 feedback fix — a restart reconcile FOLDS a chatty child's missed
/// backlog (N un-notified turns) into ONE idle-marked notification carrying
/// the latest text, instead of replaying the narration turn by turn; a
/// second reconcile stays a no-op.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delegation_reconcile_folds_missed_backlog_into_one_notification() {
    use patele_harness::execution::turns_mirror::{append_turn, read_all_turns, TurnRecord};
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let gateway = delegation_gateway(&project_dir).await;

    let parent_sid = {
        let mut gw = gateway.lock().await;
        gw.create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid
    };
    let child_sid = "s98";
    for n in 1..=3 {
        append_turn(
            &project_dir,
            child_sid,
            &TurnRecord {
                exec_turn_id: Some(format!("{child_sid}-1")),
                turn_id: format!("{child_sid}-{n}"),
                ts: chrono::Utc::now(),
                vendor: "pi".into(),
                role: String::new(),
                user: String::new(),
                assistant: format!("checkpoint {n}"),
                usage: serde_json::Value::Null,
                status: None,
                tool_calls: vec![],
                attachments: vec![],
                outcome: None,
                error_kind: None,
                error: None,
                conclusion: None,
                continues_exec_turn: None,
            },
        )
        .unwrap();
    }
    Gateway::seed_delegation_store_for_test(
        &project_dir,
        &DelegationStoreClaim::for_test(child_sid),
        &test_delegation_store(
            &parent_sid,
            patele_harness::NotifyMode::Final,
            None,
            Some(format!("{child_sid}-1")),
        ),
    )
    .unwrap();

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    let notifications = |dir: &std::path::Path, psid: &str| {
        read_all_turns(dir, psid)
            .unwrap_or_default()
            .into_iter()
            .filter(|turn| turn.user.contains(" done · "))
            .collect::<Vec<_>>()
    };
    let mut got: Vec<TurnRecord> = vec![];
    for _ in 0..200 {
        got = notifications(&project_dir, &parent_sid);
        if !got.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(got.len(), 1, "backlog folds into ONE notification");
    assert!(
        got[0].user.contains("checkpoint 3"),
        "the folded notification carries the LATEST text: {}",
        got[0].user
    );
    assert!(got[0].user.starts_with(&format!("{child_sid} done · ")));

    Gateway::reconcile_delegations(Arc::clone(&gateway)).await;
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        notifications(&project_dir, &parent_sid).len(),
        1,
        "a second reconcile is a no-op (covered turns all recorded)"
    );
}

/// `/sessions` renders a delegation tree: children indented `└─ ` under
/// their parent; a non-local host + title annotate the row.
#[tokio::test]
async fn delegation_sessions_tree_indents_children() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gw = Gateway::new(fake, "alpha", &project_dir);
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gw.bind_operator_allowlist("mock", ["chat-1".to_string()]);
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(etx);
    tokio::spawn(async move { while erx.recv().await.is_some() {} });

    let parent = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let child = gw
        .create_delegated_session(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: parent.clone(),
                depth: 0,
                role: String::new(),
            }),
            None,
        )
        .await
        .unwrap()
        .sid;
    // Web chat drives the fleet (`all` scope, own-pool visibility).
    let out = gw
        .render_sessions(&ChatKey::new("mock", "chat-1", "alice"), true)
        .await;
    // Parent row precedes the indented child row (roleless → `sid pi`).
    let pline = format!("{parent} pi");
    let cline = format!("└─ {child} pi");
    let pi = out
        .find(&pline)
        .unwrap_or_else(|| panic!("parent row: {out}"));
    let ci = out
        .find(&cline)
        .unwrap_or_else(|| panic!("indented child row: {out}"));
    assert!(pi < ci, "child indented under parent:\n{out}");
}

/// `ancestor_chain` (the stop-descendant + cycle basis): a child's chain
/// includes its parent; a sibling's does not.
#[tokio::test]
async fn delegation_ancestor_chain_walks_parent_links() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gw = Gateway::new(fake, "alpha", &project_dir);
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(etx);
    tokio::spawn(async move { while erx.recv().await.is_some() {} });

    let parent = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let child = gw
        .create_delegated_session(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: parent.clone(),
                depth: 0,
                role: String::new(),
            }),
            None,
        )
        .await
        .unwrap()
        .sid;
    let sibling = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let chain = gw.ancestor_chain(&child);
    assert!(chain.contains(&parent), "child's chain reaches its parent");
    assert!(chain.contains(&child), "chain includes self");
    assert!(
        !chain.contains(&sibling),
        "an unrelated sibling is NOT an ancestor"
    );
}

// ========================================================================
// v0.9.0 W4 (F4) — GatewayEventKind::Delegation broadcast (team view SSE).
// ========================================================================

/// A delegated spawn's `delegation_spawned` emit point ALSO broadcasts a
/// `GatewayEventKind::Delegation` (the team view's live twin) — fires even
/// with `project_paths` unset (no progress.jsonl write side effect needed
/// for the broadcast leg; see `emit_delegation_progress`'s doc). `sid` is
/// `None` (not a per-session event) and `slug` names the project — the
/// team view's global SSE ACL key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegated_spawn_broadcasts_delegation_event_with_slug() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().to_path_buf();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gw = Gateway::new(fake, "alpha", &project_dir);
    let mut events = gw.subscribe_events();
    // No mpsc sink wired: `emit_user_signal` falls back to the raw
    // broadcast (still exercises the SAME `Delegation` construction path
    // `emit_delegation_progress` uses at every call site).

    let parent = gw
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let child = gw
        .create_delegated_session(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
            Some(DelegationParent {
                sid: parent.clone(),
                depth: 0,
                role: "brain".into(),
            }),
            Some("research task".into()),
        )
        .await
        .unwrap()
        .sid;

    let ev = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let ev = events.recv().await.expect("broadcast still open");
            if matches!(ev.kind, GatewayEventKind::Delegation { .. }) {
                return ev;
            }
        }
    })
    .await
    .expect("a Delegation broadcast arrives");

    assert_eq!(
        ev.sid, None,
        "a Delegation event names two sessions, not one"
    );
    assert_eq!(ev.slug.as_deref(), Some("alpha"));
    match ev.kind {
        GatewayEventKind::Delegation {
            relation,
            parent_sid,
            child_sid,
            title,
            reason,
        } => {
            assert_eq!(relation, "spawned");
            assert_eq!(parent_sid, parent);
            assert_eq!(child_sid, child);
            assert_eq!(title.as_deref(), Some("research task"));
            assert_eq!(reason, None);
        }
        _ => unreachable!("filtered above"),
    }
}

#[tokio::test]
async fn inbox_create_list_and_cancel_use_current_session() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role(tmp.path(), "reviewer");
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    gateway
        .enable_persistence(tmp.path().join("patele-home"))
        .unwrap();

    gateway
        .handle_text("mock", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    let created = gateway
        .handle_text(
            "mock",
            "chat-1",
            "alice",
            "/inbox +30m review the release notes",
        )
        .await
        .unwrap();
    assert!(created[0].contains("scheduled d1 → s1"), "{created:?}");

    let listed = gateway
        .handle_text("mock", "chat-1", "alice", "/inbox")
        .await
        .unwrap();
    assert!(listed[0].contains("d1 · s1"), "{listed:?}");
    assert!(listed[0].contains("review the release notes"));

    let cancelled = gateway
        .handle_text("mock", "chat-1", "alice", "/inbox cancel d1")
        .await
        .unwrap();
    assert_eq!(cancelled, vec!["cancelled d1"]);
    assert!(gateway.scheduled_items_for_sid("s1").unwrap().is_empty());
}

#[tokio::test]
async fn inbox_list_reuses_the_owners_pools_acl() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role(tmp.path(), "reviewer");
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    // The owner's own chat(s): named in the bot allowlist ⇒ operator.
    gateway.bind_operator_allowlist("telegram", ["chat-1".to_string(), "chat-2".to_string()]);

    gateway
        .handle_text("telegram", "chat-1", "alice", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("telegram", "chat-1", "alice", "/inbox +30m own-message")
        .await
        .unwrap();
    gateway
        .handle_text("telegram", "chat-2", "bob", "/new pi reviewer")
        .await
        .unwrap();
    gateway
        .handle_text("telegram", "chat-2", "bob", "/inbox +30m foreign-message")
        .await
        .unwrap();
    let web_sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    gateway
        .create_scheduled_message(
            &web_sid,
            "web-pool-message".into(),
            chrono::Utc::now() + chrono::Duration::minutes(30),
            "user:web-api".into(),
            None,
        )
        .unwrap();

    let listed = gateway
        .handle_text("telegram", "chat-1", "alice", "/inbox")
        .await
        .unwrap();
    assert!(listed[0].contains("own-message"), "{listed:?}");
    assert!(listed[0].contains("web-pool-message"), "{listed:?}");
    // chat-2 is the owner's other NAMED chat: its schedule is in the pool.
    assert!(listed[0].contains("foreign-message"), "{listed:?}");
}

#[tokio::test]
async fn scheduled_slash_body_fires_as_literal_user_turn() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role(tmp.path(), "reviewer");
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let item = gateway
        .create_scheduled_message(
            &sid,
            "/model opus".into(),
            chrono::Utc::now() + chrono::Duration::minutes(5),
            "user:web-api".into(),
            None,
        )
        .unwrap();
    gateway
        .scheduled_items
        .get_mut(&item.id)
        .unwrap()
        .item
        .send_at = chrono::Utc::now() - chrono::Duration::seconds(1);
    // Exercise the cold-start pending_turns leg too: the literal flag must
    // survive enqueue/drain rather than turning `/model` into a directive.
    fake.live.store(false, Ordering::SeqCst);

    gateway.fire_due_scheduled(chrono::Utc::now()).await;

    let submissions = fake.submissions.lock().await.clone();
    assert!(submissions.iter().any(|(_, text)| text == "/model opus"));
    assert!(fake.directives.lock().await.is_empty());
    assert!(gateway.scheduled_items_for_sid(&sid).unwrap().is_empty());
}

#[tokio::test]
async fn cron_tasks_create_list_update_delete_and_fire_due_once() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role(tmp.path(), "reviewer");
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;

    // Invalid expression rejected before any id is minted.
    assert!(gateway
        .create_cron_task(&sid, "x".into(), "not a cron".into(), "user:web-api".into())
        .is_err());

    let task = gateway
        .create_cron_task(
            &sid,
            "daily report".into(),
            "0 9 * * *".into(),
            "user:web-api".into(),
        )
        .unwrap();
    assert_eq!(task.id, "t1");
    assert!(task.enabled);
    assert!(task.next_run_after(chrono::Utc::now()).is_some());
    let persisted = crate::cron::read_cron(tmp.path(), &sid).unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].cron, "0 9 * * *");

    // Update text + expression + disable.
    let updated = gateway
        .update_cron_task(
            &sid,
            "t1",
            Some("edited report".into()),
            Some("*/5 * * * *".into()),
            Some(false),
        )
        .unwrap();
    assert_eq!(updated.text, "edited report");
    assert_eq!(updated.cron, "*/5 * * * *");
    assert!(!updated.enabled);

    // Re-enable and force it due: exactly one run reaches the adapter.
    let enabled = gateway
        .update_cron_task(&sid, "t1", None, None, Some(true))
        .unwrap();
    assert!(enabled.enabled);
    gateway.cron_tasks.get_mut("t1").unwrap().task.last_run_at =
        Some(chrono::Utc::now() - chrono::Duration::minutes(10));
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    Gateway::fire_due_cron_tasks_shared(Arc::clone(&gateway)).await;
    Gateway::fire_due_cron_tasks_shared(Arc::clone(&gateway)).await;

    let submissions = fake.submissions.lock().await.clone();
    assert_eq!(
        submissions
            .iter()
            .filter(|(_, text)| text == "edited report")
            .count(),
        1,
        "the cron run fires once per owed occurrence: {submissions:?}"
    );
    let mut guard = gateway.lock().await;
    let tasks = guard.cron_tasks_for_sid(&sid).unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].last_run_at.is_some());
    assert!(tasks[0].last_error.is_none());
    guard.delete_cron_task(&sid, "t1").unwrap();
    assert!(guard.cron_tasks_for_sid(&sid).unwrap().is_empty());
    assert!(crate::cron::read_cron(tmp.path(), &sid).unwrap().is_empty());
}

#[tokio::test]
async fn deferred_cron_task_creates_session_only_at_first_fire() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    let spawn = crate::cron::CronSpawnSpec {
        vendor: "pi".into(),
        model: None,
        effort: None,
    };
    let task = gateway
        .create_deferred_cron_task(
            "alpha".into(),
            "lazy ping".into(),
            "0 9 * * *".into(),
            "user:web-api".into(),
            spawn,
        )
        .unwrap();
    assert_eq!(task.id, "t1");
    assert!(task.sid.is_empty());
    assert!(
        gateway.sessions.is_empty(),
        "no empty session before first fire"
    );
    assert_eq!(crate::cron::read_pending_cron(tmp.path()).unwrap().len(), 1);
    assert!(crate::cron::read_cron(tmp.path(), &task.id)
        .unwrap()
        .is_empty());

    // Project-scoped edit works before a session exists.
    let edited = gateway
        .update_cron_task_for_project(
            "alpha",
            "t1",
            Some("lazy ping edited".into()),
            Some("*/5 * * * *".into()),
            None,
        )
        .unwrap();
    assert_eq!(edited.text, "lazy ping edited");
    assert!(edited.sid.is_empty());
    // Session-scoped address does not match a deferred task.
    assert!(gateway
        .update_cron_task("", "t1", Some("nope".into()), None, None)
        .is_err());
    assert!(gateway.delete_project_cron_task("other", "t1").is_err());

    // Force due → first fire creates the session lazily, binds the task, and
    // submits the turn once.
    gateway.cron_tasks.get_mut("t1").unwrap().task.last_run_at =
        Some(chrono::Utc::now() - chrono::Duration::minutes(10));
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    Gateway::fire_due_cron_tasks_shared(Arc::clone(&gateway)).await;

    let submissions = fake.submissions.lock().await.clone();
    assert!(
        submissions
            .iter()
            .any(|(_, text)| text == "lazy ping edited"),
        "deferred task fires at the first due time: {submissions:?}"
    );
    let mut guard = gateway.lock().await;
    assert_eq!(
        guard.sessions.len(),
        1,
        "exactly one session created lazily"
    );
    let tasks = guard.cron_tasks_all();
    assert_eq!(tasks.len(), 1);
    let bound = tasks[0].clone();
    assert_eq!(bound.id, "t1");
    assert!(!bound.sid.is_empty());
    assert!(bound.last_run_at.is_some());
    assert!(bound.last_error.is_none());
    assert!(guard.sessions.contains_key(&bound.sid));
    assert_eq!(
        crate::cron::read_cron(tmp.path(), &bound.sid)
            .unwrap()
            .len(),
        1
    );
    assert!(crate::cron::read_pending_cron(tmp.path())
        .unwrap()
        .is_empty());
    // Cleanup addressable by project now that it is bound? It is bound to a
    // session, so project-scoped delete no longer matches.
    assert!(guard.delete_project_cron_task("alpha", "t1").is_err());
    guard.delete_cron_task(&bound.sid, "t1").unwrap();
}

#[tokio::test]
async fn scheduled_edit_updates_pending_text_and_time_only() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role(tmp.path(), "reviewer");
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let first = chrono::Utc::now() + chrono::Duration::minutes(5);
    let item = gateway
        .create_scheduled_message(&sid, "old text".into(), first, "user:web-api".into(), None)
        .unwrap();

    let new_time = chrono::Utc::now() + chrono::Duration::minutes(12);
    let updated = gateway
        .update_scheduled_message(&sid, &item.id, Some("edited text".into()), Some(new_time))
        .unwrap();
    assert_eq!(updated.id, item.id);
    assert_eq!(updated.text, "edited text");
    assert_eq!(updated.send_at, new_time);
    assert_eq!(updated.status, crate::scheduled::ScheduledStatus::Pending);
    // Persisted to the session's scheduled.json as well.
    let persisted = crate::scheduled::read_scheduled(tmp.path(), &sid).unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].text, "edited text");
    assert_eq!(persisted[0].send_at, new_time);

    // Wrong sid cannot address the row.
    assert!(gateway
        .update_scheduled_message("s999", &item.id, Some("x".into()), None)
        .is_err());
    // Empty text and past time are refused.
    assert!(gateway
        .update_scheduled_message(&sid, &item.id, Some("  ".into()), None)
        .is_err());
    assert!(gateway
        .update_scheduled_message(
            &sid,
            &item.id,
            None,
            Some(chrono::Utc::now() - chrono::Duration::seconds(1)),
        )
        .is_err());

    // Failed rows are not editable (dismiss + reschedule instead).
    gateway
        .scheduled_items
        .get_mut(&item.id)
        .unwrap()
        .item
        .status = crate::scheduled::ScheduledStatus::Failed;
    let err = gateway
        .update_scheduled_message(&sid, &item.id, Some("nope".into()), None)
        .unwrap_err();
    assert!(err.to_string().contains("only pending"));
}

/// Issue #210 follow-up: a scheduled row whose submit panics after the
/// line was delivered fires exactly once (it is failed, not retried), and
/// the rows due after it in the same batch still fire.
#[tokio::test]
async fn scheduled_fire_that_panics_fires_once_and_later_rows_still_fire() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role(tmp.path(), "reviewer");
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let mut sids = Vec::new();
    for _ in 0..2 {
        sids.push(
            gateway
                .create_session_api(
                    "alpha".into(),
                    "reviewer".into(),
                    AgentVendor::Pi,
                    PermissionMode::Skip,
                )
                .await
                .unwrap()
                .sid,
        );
    }
    let mut ids = Vec::new();
    for (sid, text, ago) in [
        (&sids[0], "PANIC_AFTER_DELIVERY", 20),
        (&sids[1], "second", 10),
    ] {
        let item = gateway
            .create_scheduled_message(
                sid,
                text.into(),
                chrono::Utc::now() + chrono::Duration::minutes(5),
                "user:web-api".into(),
                None,
            )
            .unwrap();
        gateway
            .scheduled_items
            .get_mut(&item.id)
            .unwrap()
            .item
            .send_at = chrono::Utc::now() - chrono::Duration::seconds(ago);
        ids.push(item.id);
    }

    gateway.fire_due_scheduled(chrono::Utc::now()).await;
    gateway.fire_due_scheduled(chrono::Utc::now()).await;

    let submissions = fake.submissions.lock().await.clone();
    let sent = |needle: &str| submissions.iter().filter(|(_, t)| t == needle).count();
    assert_eq!(sent("PANIC_AFTER_DELIVERY"), 1, "fired exactly once");
    assert_eq!(sent("second"), 1, "the later row still fired");
    let poison = &gateway.scheduled_items[&ids[0]].item;
    assert_eq!(poison.status, crate::scheduled::ScheduledStatus::Failed);
    assert_eq!(poison.fail_reason.as_deref(), Some("panicked while firing"));
    assert!(
        !gateway.scheduled_items.contains_key(&ids[1]),
        "second completed"
    );
}

/// A due scheduled row that cold-resumes a stopped/released session must not
/// hold the gateway mutex across the vendor spawn: the Pi bridge calls `/mcp`
/// while starting, and holding the lock deadlocked the handshake until its 90s
/// timeout (the row then failed with "Pi RPC 握手超时" instead of delivering).
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn scheduled_fire_does_not_hold_gateway_lock_across_cold_resume() {
    let tmp = tempfile::TempDir::new().unwrap();
    let barrier = Arc::new(TestStartBarrier::default());
    let adapters: Arc<std::sync::Mutex<Vec<Arc<FakeAdapter>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory: crate::daemon::AdapterFactory = {
        let barrier = Arc::clone(&barrier);
        let adapters = Arc::clone(&adapters);
        Arc::new(move |vendor, _| {
            let adapter =
                Arc::new(FakeAdapter::new(vendor).with_start_barrier(Arc::clone(&barrier)));
            adapters.lock().unwrap().push(Arc::clone(&adapter));
            adapter as Arc<dyn HarnessAdapter + Send + Sync>
        })
    };
    let mut gateway = Gateway::new_with_factory(factory, "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let item = gateway
        .create_scheduled_message(
            &sid,
            "hello from the queue".into(),
            chrono::Utc::now() + chrono::Duration::minutes(5),
            "user:web-api".into(),
            None,
        )
        .unwrap();
    gateway
        .scheduled_items
        .get_mut(&item.id)
        .unwrap()
        .item
        .send_at = chrono::Utc::now() - chrono::Duration::seconds(1);
    // Release the session so firing must cold-resume it on a fresh adapter.
    gateway.stop_session_detached(&sid).await.unwrap();
    barrier.arm();
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));

    let fire = tokio::spawn(Gateway::fire_due_scheduled_shared(Arc::clone(&gateway)));
    barrier.wait_until_entered(1).await;

    // While the vendor spawn is blocked, other gateway work can still run.
    let probe = tokio::time::timeout(std::time::Duration::from_millis(500), gateway.lock()).await;
    assert!(
        probe.is_ok(),
        "gateway lock must not be held across a scheduled cold resume"
    );
    drop(probe);

    barrier.release_all();
    tokio::time::timeout(std::time::Duration::from_secs(5), fire)
        .await
        .expect("scheduled fire must not hang")
        .expect("scheduled fire task must not panic");

    let all_adapters = adapters.lock().unwrap().clone();
    assert!(
        all_adapters.len() >= 2,
        "the released session was cold-resumed on a fresh adapter"
    );
    let mut submissions = Vec::new();
    for adapter in all_adapters {
        submissions.extend(adapter.submissions.lock().await.clone());
    }
    assert!(
        submissions
            .iter()
            .any(|(_, text)| text == "hello from the queue"),
        "the scheduled body reached the resumed session: {submissions:?}"
    );
    let mut guard = gateway.lock().await;
    assert!(
        guard.scheduled_items_for_sid(&sid).unwrap().is_empty(),
        "the fired row is completed, not failed"
    );
}

#[tokio::test]
async fn scheduled_id_counter_survives_cancel_and_daemon_restart() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_role(&project_dir, "reviewer");
    let root = tmp.path().join("home");
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", &project_dir);
    gateway.enable_persistence(&root).unwrap();
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let first = gateway
        .create_scheduled_message(
            &sid,
            "first".into(),
            chrono::Utc::now() + chrono::Duration::minutes(5),
            "user:web-api".into(),
            None,
        )
        .unwrap();
    assert_eq!(first.id, "d1");
    gateway.cancel_scheduled_message(&sid, "d1").unwrap();
    drop(gateway);

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut restored = Gateway::new(fake, "alpha", &project_dir);
    restored.enable_persistence(&root).unwrap();
    let second = restored
        .create_scheduled_message(
            &sid,
            "second".into(),
            chrono::Utc::now() + chrono::Duration::minutes(10),
            "user:web-api".into(),
            None,
        )
        .unwrap();
    assert_eq!(second.id, "d2", "cancelled ids are never reused");
}

#[tokio::test]
async fn scheduled_restart_catch_up_marks_over_24h_failed_then_gc_expires_it() {
    let tmp = tempfile::TempDir::new().unwrap();
    seed_role(tmp.path(), "reviewer");
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let item = gateway
        .create_scheduled_message(
            &sid,
            "too old".into(),
            chrono::Utc::now() + chrono::Duration::minutes(5),
            "user:web-api".into(),
            None,
        )
        .unwrap();
    gateway
        .scheduled_items
        .get_mut(&item.id)
        .unwrap()
        .item
        .send_at = chrono::Utc::now() - chrono::Duration::hours(25);

    gateway.fire_due_scheduled(chrono::Utc::now()).await;
    let failed = gateway.scheduled_items_for_sid(&sid).unwrap();
    assert_eq!(failed[0].status, crate::scheduled::ScheduledStatus::Failed);
    assert!(failed[0]
        .fail_reason
        .as_deref()
        .unwrap()
        .contains("older than 24 hours"));
    assert!(fake.submissions.lock().await.is_empty());

    gateway
        .scheduled_items
        .get_mut(&item.id)
        .unwrap()
        .item
        .failed_at = Some(chrono::Utc::now() - chrono::Duration::hours(25));
    assert!(gateway.scheduled_items_for_sid(&sid).unwrap().is_empty());
}

// ---- threaded channels (chat): one thread = one session (#19) ----------

/// One inbound message posted in `thread` of the conversation `conv-1` —
/// the shape the daemon hands over for a channel whose
/// `session_threads()` is true.
async fn say_in_thread(gateway: &mut Gateway, thread: &str, text: &str) -> Vec<String> {
    gateway
        .handle_message("mock", "conv-1", "alice", Some(thread), "", text, &[], None)
        .await
        .unwrap()
}

fn thread_key(thread: &str) -> ChatKey {
    ChatKey::new("mock", "conv-1", "alice").with_thread(Some(thread))
}

/// The next sink (IM leg) `Answer` whose content contains `needle`.
async fn recv_sink_answer_containing(
    sink: &mut tokio::sync::mpsc::UnboundedReceiver<GatewayEvent>,
    needle: &str,
) -> GatewayEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let ev = sink.recv().await.expect("gateway sink remains open");
            if matches!(ev.kind, GatewayEventKind::Answer) && ev.content.contains(needle) {
                return ev;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("an IM-leg answer containing {needle:?} arrives"))
}

/// A gateway whose every spawn gets its own fake (own event queue) that
/// closes each turn, wired to an IM sink — the setup the answer-path
/// tests below share.
fn threaded_answer_gateway(
    dir: &Path,
) -> (Gateway, tokio::sync::mpsc::UnboundedReceiver<GatewayEvent>) {
    let factory: crate::daemon::AdapterFactory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter::new(vendor).with_turn_boundary())
            as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let mut gateway = Gateway::new_with_factory(factory, "alpha", dir);
    gateway.register_project("alpha", dir);
    let (tx, sink) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    (gateway, sink)
}

/// A thread is a session's tab: a new thread's first plain message spawns
/// a session of its own and binds the thread to it, each thread keeps
/// talking to its own session, and the project is the CONVERSATION's — a
/// thread that never typed `/cd` works where another thread `/cd`'d.
#[tokio::test]
async fn each_thread_of_a_conversation_spawns_and_keeps_its_own_session() {
    let fake = Arc::new(FakeAdapter::default());
    let alpha = tempfile::TempDir::new().unwrap();
    let beta = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.path());
    gateway.register_project("beta", beta.path());

    say_in_thread(&mut gateway, "100.1", "/cd beta").await;
    say_in_thread(&mut gateway, "100.1", "hello from A").await;
    say_in_thread(&mut gateway, "200.2", "hello from B").await;

    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "a new thread spawns its own session"
    );
    assert_eq!(
        gateway.current_session.get(&thread_key("100.1")),
        Some("s1".to_string())
    );
    assert_eq!(
        gateway.current_session.get(&thread_key("200.2")),
        Some("s2".to_string())
    );
    for sid in ["s1", "s2"] {
        assert_eq!(
            gateway.sessions[sid].project, "beta",
            "{sid} works in the conversation's project"
        );
    }

    // B's spawn re-pointed only B: A's next message still reaches s1.
    say_in_thread(&mut gateway, "100.1", "again from A").await;
    assert_eq!(fake.starts.load(Ordering::SeqCst), 2);
    let last = fake.submissions.lock().await.last().cloned().unwrap();
    assert!(
        last.0.ends_with("-s1") && last.1.contains("again from A"),
        "A's follow-up goes to A's session: {last:?}"
    );

    // The conversation itself is nobody's tab, and the ACL re-check keeps
    // every thread route (ownership is the conversation's, not a thread's).
    assert_eq!(
        gateway
            .current_session
            .get(&ChatKey::new("mock", "conv-1", "alice")),
        None
    );
    gateway.drop_dead_session_routes();
    assert_eq!(
        gateway
            .current_session
            .threads_bound_to("mock", "conv-1", "s1"),
        vec!["100.1".to_string()]
    );
    assert_eq!(
        gateway.current_project.get(&thread_key("300.3")),
        Some("beta".to_string()),
        "a brand-new thread already works in the conversation's project"
    );
}

/// `/cd` in a thread never pulls a session that lives in another thread
/// into this one: a fresh thread stays free (its next message spawns), a
/// thread whose session is already in the project keeps it, and a thread
/// whose session is elsewhere is freed for a new session in the project.
#[tokio::test]
async fn cd_in_a_thread_never_adopts_another_threads_session() {
    let fake = Arc::new(FakeAdapter::default());
    let alpha = tempfile::TempDir::new().unwrap();
    let beta = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.path());
    gateway.register_project("alpha", alpha.path());
    gateway.register_project("beta", beta.path());

    say_in_thread(&mut gateway, "100.1", "hello from A").await;
    assert_eq!(
        gateway.current_session.get(&thread_key("100.1")),
        Some("s1".to_string())
    );

    // A fresh thread `/cd`s into s1's project: s1 stays A's alone.
    let reply = say_in_thread(&mut gateway, "200.2", "/cd alpha").await;
    assert!(
        reply[0].contains("next message starts a session there"),
        "{reply:?}"
    );
    assert_eq!(gateway.current_session.get(&thread_key("200.2")), None);
    say_in_thread(&mut gateway, "200.2", "hello from B").await;
    assert_eq!(
        gateway.current_session.get(&thread_key("200.2")),
        Some("s2".to_string()),
        "the fresh thread gets a session of its own"
    );

    // A thread whose session is already in the project keeps it.
    say_in_thread(&mut gateway, "100.1", "/cd alpha").await;
    assert_eq!(
        gateway.current_session.get(&thread_key("100.1")),
        Some("s1".to_string())
    );

    // A thread whose session is elsewhere is freed, not re-pointed.
    say_in_thread(&mut gateway, "100.1", "/cd beta").await;
    assert_eq!(gateway.current_session.get(&thread_key("100.1")), None);
    assert_eq!(
        gateway.current_session.get(&thread_key("200.2")),
        Some("s2".to_string()),
        "another thread's session is untouched"
    );
    say_in_thread(&mut gateway, "100.1", "now in beta").await;
    let sid = gateway.current_session.get(&thread_key("100.1")).unwrap();
    assert_eq!(gateway.sessions[&sid].project, "beta");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 3);
}

/// Two first messages racing into ONE new thread spawn once (the claim is
/// per thread, like the focus slot it guards); first messages in two
/// different new threads each get their own session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn racing_first_messages_spawn_once_per_thread() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(
        FakeAdapter::new(AgentVendor::Pi).with_start_delay(std::time::Duration::from_millis(80)),
    );
    let mut gw = Gateway::new(fake.clone(), "alpha", tmp.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gw.set_event_sink(tx);
    let gateway = Arc::new(tokio::sync::Mutex::new(gw));

    let mut tasks = Vec::new();
    for (i, thread) in ["100.1", "100.1", "200.2", "200.2"].into_iter().enumerate() {
        let gw = Arc::clone(&gateway);
        tasks.push(tokio::spawn(async move {
            Gateway::handle_message_shared(
                gw,
                "mock",
                "conv-1",
                "alice",
                Some(thread),
                &format!("m-{i}"),
                &format!("msg {i}"),
                &[],
                None,
            )
            .await
        }));
    }
    for t in tasks {
        let r = t.await.unwrap();
        assert!(r.is_ok(), "every racing first message succeeds: {r:?}");
    }

    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        2,
        "one spawn per new thread, never two for the same thread"
    );
    assert_eq!(fake.submissions.lock().await.len(), 4, "no message dropped");
    let g = gateway.lock().await;
    let a = g.current_session.get(&thread_key("100.1")).unwrap();
    let b = g.current_session.get(&thread_key("200.2")).unwrap();
    assert_ne!(a, b, "each thread is bound to its own session");
}

/// The answer of a thread's own session lands IN that thread and needs no
/// `[sid …]` label — the thread is its tab, so it is "focused" there even
/// though another thread of the same conversation spawned more recently.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_threads_answer_lands_in_its_thread_unlabelled() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (mut gateway, mut sink) = threaded_answer_gateway(tmp.path());

    say_in_thread(&mut gateway, "100.1", "first in A").await;
    recv_sink_answer_containing(&mut sink, "first in A").await;
    say_in_thread(&mut gateway, "200.2", "first in B").await;
    recv_sink_answer_containing(&mut sink, "first in B").await;

    say_in_thread(&mut gateway, "100.1", "ping from A").await;
    let answer = recv_sink_answer_containing(&mut sink, "ping from A").await;
    assert_eq!(answer.sid.as_deref(), Some("s1"));
    assert_eq!(answer.thread_ts.as_deref(), Some("100.1"));
    assert!(
        !answer.content.starts_with("[s1 "),
        "a thread's own session is not a second speaker there: {}",
        answer.content
    );
}

/// `docs-local/issues/#14①` on a threaded channel: an INTERNAL turn (a
/// delegation completion notification) resets `reply_to` to the owner,
/// and an owner is a conversation, never a thread. Without re-attaching the
/// session's thread the answer read as "not focused" (no thread route
/// points at the bare conversation) and lost its IM leg; with it, it lands
/// in the thread the session lives in. Both the lock-narrowed notifier path
/// and the inline submit path.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn an_internal_turns_answer_reaches_the_sessions_thread() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (mut gateway, mut sink) = threaded_answer_gateway(tmp.path());
    say_in_thread(&mut gateway, "100.1", "first in A").await;
    recv_sink_answer_containing(&mut sink, "first in A").await;
    say_in_thread(&mut gateway, "200.2", "first in B").await;
    recv_sink_answer_containing(&mut sink, "first in B").await;

    gateway
        .submit_to_sid("s2", "s8 done · turn 1\nanswer".into())
        .await
        .unwrap();
    let inline = recv_sink_answer_containing(&mut sink, "s8 done").await;
    assert_eq!(inline.sid.as_deref(), Some("s2"));
    assert_eq!(inline.thread_ts.as_deref(), Some("200.2"));

    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    Gateway::submit_to_sid_shared(
        Arc::clone(&gateway),
        "s1",
        "s9 done · turn 1\nanswer".into(),
        GatewayDeadline::start(),
    )
    .await
    .unwrap();
    let delivered = recv_sink_answer_containing(&mut sink, "s9 done").await;
    assert_eq!(delivered.sid.as_deref(), Some("s1"));
    assert_eq!(delivered.thread_ts.as_deref(), Some("100.1"));
    assert!(
        !delivered.content.starts_with("[s1 "),
        "the thread's own session is not labelled: {}",
        delivered.content
    );
}

/// The owner's IM chats share one session POOL but never one push: a
/// session the owner's Telegram chat created is listed and `/use`-able from
/// the owner's chat, and once chat switched to it its follow-ups (an
/// internal turn's answer) go to chat ONLY — until Telegram drives it
/// again. A sender who is not a named operator still sees nothing.
#[tokio::test]
async fn the_owners_chats_share_sessions_but_a_session_pushes_to_one() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (mut gateway, mut sink) = threaded_answer_gateway(tmp.path());
    gateway.bind_operator_allowlist("telegram", ["339".to_string()]);
    gateway.bind_operator_allowlist("slack", ["U1".to_string()]);

    gateway
        .handle_text("telegram", "339", "339", "hello from telegram")
        .await
        .unwrap();
    recv_sink_answer_containing(&mut sink, "hello from telegram").await;
    let tg = ChatKey::new("telegram", "339", "339");
    let sid = gateway
        .current_session
        .get(&tg)
        .expect("telegram spawned a session");

    // chat (the owner, named by member id) sees and takes it.
    let listed = gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("1.1"),
            "1.1",
            "/sessions",
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(
        listed.join("\n").contains(&sid),
        "listed on Slack: {listed:?}"
    );
    gateway
        .handle_message(
            "slack",
            "C1",
            "U1",
            Some("1.1"),
            "1.1",
            &format!("/use {sid}"),
            &[],
            None,
        )
        .await
        .unwrap();

    // A follow-up nobody typed goes where the session was switched to.
    gateway
        .submit_to_sid(&sid, "s9 done · turn 1\nanswer".into())
        .await
        .unwrap();
    let follow_up = recv_sink_answer_containing(&mut sink, "s9 done").await;
    assert_eq!(follow_up.channel, "slack");
    assert_eq!(follow_up.thread_ts.as_deref(), Some("1.1"));
    assert!(
        !std::iter::from_fn(|| sink.try_recv().ok())
            .any(|e| e.channel == "telegram" && e.content.contains("s9 done")),
        "never a second push to Telegram"
    );

    // Telegram drives it again → its follow-ups come back to Telegram.
    gateway
        .handle_text("telegram", "339", "339", "back on telegram")
        .await
        .unwrap();
    recv_sink_answer_containing(&mut sink, "back on telegram").await;
    gateway
        .submit_to_sid(&sid, "s10 done · turn 1\nanswer".into())
        .await
        .unwrap();
    let back = recv_sink_answer_containing(&mut sink, "s10 done").await;
    assert_eq!(back.channel, "telegram");

    // Someone the chat allowlist does not name sees nothing of it.
    let stranger = gateway
        .handle_message(
            "slack",
            "C2",
            "U9",
            Some("2.2"),
            "2.2",
            "/sessions",
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(
        !stranger.join("\n").contains(&sid),
        "a guest sees no owner session: {stranger:?}"
    );
}

/// The reattach rule itself: an owner target gets back the one thread the
/// session lives in; binding the session to another thread MOVES it (the
/// left thread is reported, never kept as a second tab); no tab (and every
/// single-stream chat) leaves the target as it was.
#[tokio::test]
async fn an_owner_target_gets_the_sessions_own_thread_back() {
    let fake = Arc::new(FakeAdapter::default());
    let tmp = tempfile::TempDir::new().unwrap();
    let gateway = Gateway::new(fake, "alpha", tmp.path());
    let owner = ChatKey::new("mock", "conv-1", "alice");
    assert!(gateway
        .current_session
        .set(&thread_key("100.1"), "s1")
        .is_empty());
    gateway.current_session.set(&thread_key("300.3"), "s2");
    assert_eq!(
        gateway
            .with_bound_thread(owner.clone(), "s1")
            .thread
            .as_deref(),
        Some("100.1")
    );

    let left = gateway.current_session.set(&thread_key("050.5"), "s1");
    assert_eq!(
        left,
        vec![thread_key("100.1").thread_focus_key()],
        "binding s1 elsewhere reports the thread it left"
    );
    assert_eq!(gateway.current_session.get(&thread_key("100.1")), None);
    assert_eq!(
        gateway
            .with_bound_thread(owner.clone(), "s1")
            .thread
            .as_deref(),
        Some("050.5"),
        "the session follows its one thread"
    );
    assert_eq!(
        gateway
            .with_bound_thread(owner.clone(), "s2")
            .thread
            .as_deref(),
        Some("300.3"),
        "another session's thread is untouched"
    );
    assert_eq!(gateway.with_bound_thread(owner.clone(), "s7"), owner);

    let telegram = ChatKey::new("telegram", "339", "339");
    let other_tg = ChatKey::new("telegram", "440", "440");
    gateway.current_session.set(&telegram, "s1");
    assert!(
        gateway.current_session.set(&other_tg, "s1").is_empty(),
        "single-stream chats never move each other's focus"
    );
    assert_eq!(gateway.current_session.get(&telegram), Some("s1".into()));
    assert_eq!(
        gateway.with_bound_thread(telegram.clone(), "s1"),
        telegram,
        "a single-stream chat is untouched"
    );
}

/// Restoring `routing.json` keeps the one-thread-per-session invariant
/// even when the file names a session in two threads: the most recent
/// thread keeps it, the other is freed; other conversations, other
/// sessions and single-stream chats are untouched.
#[test]
fn restored_routes_keep_one_thread_per_session() {
    let routes = FocusRoutes::new(FocusScope::Thread);
    let route = |chat: ChatKey, value: &str| SavedGatewayRoute {
        chat,
        value: value.to_string(),
    };
    let other_conv = ChatKey::new("mock", "conv-2", "bob").with_thread(Some("100.1"));
    let telegram_a = ChatKey::new("telegram", "339", "339");
    let telegram_b = ChatKey::new("telegram", "440", "440");
    routes.load_saved(
        vec![
            route(thread_key("100.1"), "s1"),
            route(thread_key("300.3"), "s1"),
            route(thread_key("200.2"), "s2"),
            route(other_conv.clone(), "s1"),
            route(telegram_a.clone(), "s1"),
            route(telegram_b.clone(), "s1"),
        ],
        |_, _| Some(0),
    );
    assert_eq!(routes.get(&thread_key("100.1")), None);
    assert_eq!(routes.get(&thread_key("300.3")), Some("s1".into()));
    assert_eq!(routes.get(&thread_key("200.2")), Some("s2".into()));
    assert_eq!(routes.get(&other_conv), Some("s1".into()));
    assert_eq!(routes.get(&telegram_a), Some("s1".into()));
    assert_eq!(routes.get(&telegram_b), Some("s1".into()));
}

/// Ownership is the conversation's: a session started in thread A is
/// listed in thread B and `@handle`-addressable from it (no spawn) — and
/// addressing it there MOVES it: it lives in one thread at a time, and the
/// thread it left is told so (its next message starts a fresh session).
#[tokio::test]
async fn a_session_from_one_thread_is_listed_and_usable_from_another() {
    let fake = Arc::new(FakeAdapter::default());
    let tmp = tempfile::TempDir::new().unwrap();
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());

    say_in_thread(&mut gateway, "100.1", "hello from A").await;
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    let listed = say_in_thread(&mut gateway, "200.2", "/sessions").await;
    assert!(
        listed.join("\n").contains("s1"),
        "thread B lists the conversation's session: {listed:?}"
    );
    say_in_thread(&mut gateway, "200.2", "@s1 over here").await;
    assert_eq!(
        fake.starts.load(Ordering::SeqCst),
        1,
        "@handle from another thread reaches the conversation's session"
    );
    let last = fake.submissions.lock().await.last().cloned().unwrap();
    assert!(last.0.ends_with("-s1") && last.1.contains("over here"));
    assert_eq!(
        gateway.current_session.get(&thread_key("200.2")),
        Some("s1".to_string())
    );

    assert_eq!(
        gateway.current_session.get(&thread_key("100.1")),
        None,
        "s1 moved: thread A is no longer its tab"
    );

    let (tx, mut sink) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    say_in_thread(&mut gateway, "300.3", "/use s1").await;
    assert_eq!(
        gateway.current_session.get(&thread_key("300.3")),
        Some("s1".to_string())
    );
    assert_eq!(gateway.current_session.get(&thread_key("200.2")), None);
    let notice = recv_sink_answer_containing(&mut sink, "moved to another thread").await;
    assert_eq!(
        notice.thread_ts.as_deref(),
        Some("200.2"),
        "the thread s1 left is told, in that thread"
    );
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

    // Later output follows s1's one thread, not the thread it left.
    let owner = ChatKey::new("mock", "conv-1", "conv-1");
    assert_eq!(
        gateway.with_bound_thread(owner, "s1").thread.as_deref(),
        Some("300.3")
    );
}

/// `routing.json` round-trips both scopes: session rows keep their thread,
/// the project row is the conversation's and carries none — and a
/// single-stream key serializes exactly as before (no `thread` field).
#[tokio::test]
async fn routing_json_keeps_thread_session_routes_and_the_conversation_project() {
    let tmp = tempfile::tempdir().unwrap();
    let alpha = tmp.path().join("alpha");
    let beta = tmp.path().join("beta");
    std::fs::create_dir_all(&alpha).unwrap();
    std::fs::create_dir_all(&beta).unwrap();
    let fake = Arc::new(FakeAdapter::default());
    {
        let mut gateway = Gateway::new(fake.clone(), "alpha", alpha.clone());
        gateway.register_project("beta", beta.clone());
        gateway.enable_persistence(tmp.path()).unwrap();
        say_in_thread(&mut gateway, "100.1", "/cd beta").await;
        say_in_thread(&mut gateway, "100.1", "hello from A").await;
        say_in_thread(&mut gateway, "200.2", "hello from B").await;
    }

    let raw = std::fs::read_to_string(crate::routing_state_path_in(tmp.path())).unwrap();
    let saved: RoutingState = serde_json::from_str(&raw).unwrap();
    let sessions: BTreeMap<Option<String>, String> = saved
        .current_session
        .iter()
        .map(|route| (route.chat.thread.clone(), route.value.clone()))
        .collect();
    assert_eq!(
        sessions,
        BTreeMap::from([
            (Some("100.1".to_string()), "s1".to_string()),
            (Some("200.2".to_string()), "s2".to_string()),
        ])
    );
    assert!(
        saved
            .current_project
            .iter()
            .all(|route| route.chat.thread.is_none() && route.value == "beta"),
        "the project route is the conversation's"
    );
    assert!(
        serde_json::to_value(ChatKey::new("telegram", "339", "339"))
            .unwrap()
            .get("thread")
            .is_none(),
        "a single-stream key keeps its old on-disk shape"
    );

    let mut restored = Gateway::new(fake, "alpha", alpha);
    restored.register_project("beta", beta);
    restored.enable_persistence(tmp.path()).unwrap();
    assert_eq!(
        restored.current_session.get(&thread_key("100.1")),
        Some("s1".to_string())
    );
    assert_eq!(
        restored.current_session.get(&thread_key("200.2")),
        Some("s2".to_string())
    );
    assert_eq!(
        restored.current_project.get(&thread_key("300.3")),
        Some("beta".to_string())
    );
}

/// A workspace registered in config.yaml but not yet in the gateway's
/// in-memory map must still list all of its sessions, including Pi-native
/// transcripts (adopted into patele metadata so normal resume works).
#[tokio::test]
async fn history_lists_workspace_and_adopts_pi_native_sessions_once() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let other_dir = tmp.path().join("other");
    std::fs::create_dir_all(&other_dir).unwrap();
    let workspace_dir = tmp.path().join("workspace").join("alice").join("demo");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    patele_core::create_project(
        &paths,
        &patele_core::NewProject {
            slug: "demo",
            dir: &workspace_dir,
            team: Some("dev"),
            owner: Some("user:u1"),
        },
    )
    .unwrap();

    // Pi's native session bucket for this workspace.
    let pi_root = tmp.path().join("pi-agent");
    let canonical = workspace_dir.canonicalize().unwrap();
    let bucket = pi_root
        .join("sessions")
        .join(patele_harness::execution::pi_sessions::encode_cwd(
            &canonical,
        ));
    std::fs::create_dir_all(&bucket).unwrap();
    let body = [
        serde_json::json!({"type":"session","version":3,"id":"pi-uuid-1","timestamp":"2026-01-01T10:00:00Z","cwd":workspace_dir}),
        serde_json::json!({"type":"message","id":"u1","timestamp":"2026-01-01T10:00:01Z","message":{"role":"user","content":"existing pi work"}}),
        serde_json::json!({"type":"message","id":"a1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"provider":"anthropic","model":"claude-sonnet-4-5"}}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    let pi_file = bucket.join("2026-01-01T10-00-00_pi-uuid-1.jsonl");
    std::fs::write(&pi_file, body).unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "other", &other_dir);
    gateway.enable_project_creation(paths.clone());

    let previous = std::env::var("PI_CODING_AGENT_DIR").ok();
    std::env::set_var("PI_CODING_AGENT_DIR", &pi_root);
    let first = gateway.list_history_sessions("demo");
    let second = gateway.list_history_sessions("demo");
    match previous {
        Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
        None => std::env::remove_var("PI_CODING_AGENT_DIR"),
    }

    assert_eq!(first.len(), 1, "one adopted Pi session: {first:?}");
    let meta = &first[0];
    assert_eq!(meta.origin, SessionOrigin::Adopted);
    assert_eq!(meta.vendor_uuid, "pi-uuid-1");
    assert_eq!(meta.title.as_deref(), Some("existing pi work"));
    assert_eq!(meta.owner, "user:u1");
    assert_eq!(
        meta.observed_model.as_deref(),
        Some("anthropic/claude-sonnet-4-5")
    );
    let sidecar_path = workspace_dir
        .join(".patele")
        .join("chat")
        .join(&meta.sid)
        .join("pi-state.json");
    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sidecar_path).unwrap()).unwrap();
    assert_eq!(sidecar["sessionId"], "pi-uuid-1");
    assert_eq!(
        sidecar["sessionFile"].as_str().unwrap(),
        pi_file.canonicalize().unwrap().to_string_lossy()
    );
    assert_eq!(
        second.len(),
        1,
        "the second listing does not re-import: {second:?}"
    );
    assert_eq!(second[0].sid, meta.sid);

    let turns =
        patele_harness::execution::turns_mirror::read_all_turns(&workspace_dir, &meta.sid).unwrap();
    assert_eq!(
        turns.len(),
        1,
        "adopted Pi transcript is mirrored into turns.jsonl"
    );
    assert_eq!(turns[0].user, "existing pi work");
    assert_eq!(turns[0].assistant, "done");

    // Simulate an already-adopted older session (e.g. s20) whose turns.jsonl
    // was never backfilled: the next listing must rebuild it from Pi's file
    // instead of leaving the web transcript blank.
    std::fs::remove_file(patele_harness::execution::turns_mirror::turns_jsonl_path(
        &workspace_dir,
        &meta.sid,
    ))
    .unwrap();
    let previous = std::env::var("PI_CODING_AGENT_DIR").ok();
    std::env::set_var("PI_CODING_AGENT_DIR", &pi_root);
    let third = gateway.list_history_sessions("demo");
    match previous {
        Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
        None => std::env::remove_var("PI_CODING_AGENT_DIR"),
    }
    assert_eq!(third.len(), 1);
    assert_eq!(third[0].sid, meta.sid);
    let backfilled =
        patele_harness::execution::turns_mirror::read_all_turns(&workspace_dir, &meta.sid).unwrap();
    assert_eq!(
        backfilled.len(),
        1,
        "empty adopted transcript is backfilled"
    );
    assert_eq!(backfilled[0].user, "existing pi work");
}

#[tokio::test]
async fn adopted_pi_session_restores_media_attachments_and_upgrades_legacy_import() {
    use patele_harness::execution::turns_mirror::{read_all_turns, turns_jsonl_path};

    let tmp = tempfile::TempDir::new().unwrap();
    let paths = PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let other_dir = tmp.path().join("other");
    std::fs::create_dir_all(&other_dir).unwrap();
    let workspace_dir = tmp.path().join("workspace").join("alice").join("demo");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    patele_core::create_project(
        &paths,
        &patele_core::NewProject {
            slug: "demo",
            dir: &workspace_dir,
            team: Some("dev"),
            owner: Some("user:u1"),
        },
    )
    .unwrap();

    let uploads = crate::transport::project_uploads_dir(&workspace_dir);
    std::fs::create_dir_all(&uploads).unwrap();
    std::fs::write(uploads.join("1700000000123-chart.png"), b"staged-chart").unwrap();
    let source_chart = workspace_dir.join("artifacts").join("chart.png");
    std::fs::create_dir_all(source_chart.parent().unwrap()).unwrap();
    std::fs::write(&source_chart, b"fresh-source-chart").unwrap();

    let pi_root = tmp.path().join("pi-agent");
    let canonical = workspace_dir.canonicalize().unwrap();
    let bucket = pi_root
        .join("sessions")
        .join(patele_harness::execution::pi_sessions::encode_cwd(
            &canonical,
        ));
    std::fs::create_dir_all(&bucket).unwrap();
    let body = [
        serde_json::json!({"type":"session","version":3,"id":"pi-media-1","timestamp":"2023-11-14T22:13:20Z","cwd":workspace_dir}),
        serde_json::json!({"type":"message","id":"u1","timestamp":"2023-11-14T22:13:20.123Z","message":{"role":"user","content":[{"type":"text","text":"show me"},{"type":"image","data":"cG5nLWJ5dGVz","mimeType":"image/png"}]}}),
        serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2023-11-14T22:13:21.123Z","message":{"role":"assistant","content":[{"type":"toolCall","name":"patele_chat_send_file","arguments":{"path":source_chart.to_string_lossy()}},{"type":"text","text":"here"}]}}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    let pi_file = bucket.join("2023-11-14T22-13-20_pi-media-1.jsonl");
    std::fs::write(&pi_file, body).unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "other", &other_dir);
    gateway.enable_project_creation(paths.clone());

    let previous = std::env::var("PI_CODING_AGENT_DIR").ok();
    std::env::set_var("PI_CODING_AGENT_DIR", &pi_root);
    let first = gateway.list_history_sessions("demo");
    match previous {
        Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
        None => std::env::remove_var("PI_CODING_AGENT_DIR"),
    }
    assert_eq!(first.len(), 1);
    let sid = first[0].sid.clone();
    let turns = read_all_turns(&workspace_dir, &sid).unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].attachments.len(), 2, "{:?}", turns[0].attachments);
    let inline = &turns[0].attachments[0];
    assert_eq!(
        inline.kind,
        patele_harness::execution::turns_mirror::AttachmentRefKind::Image
    );
    assert_eq!(inline.name, "image-1.png");
    assert_eq!(
        std::fs::read(uploads.join(&inline.id)).unwrap(),
        b"png-bytes"
    );
    let chart = &turns[0].attachments[1];
    assert_eq!(
        chart.kind,
        patele_harness::execution::turns_mirror::AttachmentRefKind::Image
    );
    assert_eq!(chart.name, "chart.png");
    assert_eq!(chart.id, "1700000000123-chart.png");
    assert_eq!(
        std::fs::read(uploads.join(&chart.id)).unwrap(),
        b"staged-chart",
        "existing staged upload is reused instead of duplicating the source"
    );
    assert_eq!(
        std::fs::read_dir(&uploads)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with("-chart.png"))
            .count(),
        1
    );

    // Simulate a legacy text-only import from the previous release: once the
    // version marker is absent, the next listing upgrades the turns in place.
    let legacy = patele_harness::execution::turns_mirror::TurnRecord {
        turn_id: format!("{sid}-pi-import-0"),
        exec_turn_id: None,
        continues_exec_turn: None,
        ts: chrono::Utc::now(),
        vendor: "pi".into(),
        role: String::new(),
        user: "show me".into(),
        assistant: "here".into(),
        conclusion: None,
        usage: serde_json::Value::Null,
        status: None,
        tool_calls: Vec::new(),
        attachments: Vec::new(),
        outcome: None,
        error_kind: None,
        error: None,
    };
    for marker in ["pi-import-v2", "pi-import-v3"] {
        let _ = std::fs::remove_file(
            workspace_dir
                .join(".patele")
                .join("chat")
                .join(&sid)
                .join(marker),
        );
    }
    std::fs::write(
        turns_jsonl_path(&workspace_dir, &sid),
        serde_json::to_string(&legacy).unwrap() + "\n",
    )
    .unwrap();
    let previous = std::env::var("PI_CODING_AGENT_DIR").ok();
    std::env::set_var("PI_CODING_AGENT_DIR", &pi_root);
    let second = gateway.list_history_sessions("demo");
    match previous {
        Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
        None => std::env::remove_var("PI_CODING_AGENT_DIR"),
    }
    assert_eq!(second.len(), 1);
    let upgraded = read_all_turns(&workspace_dir, &sid).unwrap();
    assert_eq!(upgraded.len(), 1);
    assert_eq!(upgraded[0].attachments.len(), 2);
    assert!(workspace_dir
        .join(".patele")
        .join("chat")
        .join(&sid)
        .join("pi-import-v3")
        .is_file());
}

#[tokio::test]
async fn resuming_from_owner_identity_binds_web_delivery_target() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", tmp.path());
    let sid = spawn_managed(&mut gateway).await;
    gateway.stop_session_detached(&sid).await.unwrap();
    gateway
        .resume_stopped_session(&sid, "user:web-api", None)
        .await
        .unwrap();
    let target = gateway.reply_target_for(&sid).expect("live reply target");
    assert_eq!(target.channel, "web");
    assert_eq!(target.chat_id, "web-api");
}

#[tokio::test]
async fn backfills_missing_pi_media_for_existing_live_transcript() {
    use patele_harness::execution::turns_mirror::{read_all_turns, turns_jsonl_path};

    let tmp = tempfile::TempDir::new().unwrap();
    let paths = PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let other_dir = tmp.path().join("other");
    std::fs::create_dir_all(&other_dir).unwrap();
    let workspace_dir = tmp.path().join("workspace").join("alice").join("demo");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    patele_core::create_project(
        &paths,
        &patele_core::NewProject {
            slug: "demo",
            dir: &workspace_dir,
            team: Some("dev"),
            owner: Some("user:web-api"),
        },
    )
    .unwrap();
    let source = workspace_dir.join("art").join("snow_dog_walk.png");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"snow-png").unwrap();

    let pi_root = tmp.path().join("pi-agent");
    let canonical = workspace_dir.canonicalize().unwrap();
    let bucket = pi_root
        .join("sessions")
        .join(patele_harness::execution::pi_sessions::encode_cwd(
            &canonical,
        ));
    std::fs::create_dir_all(&bucket).unwrap();
    let body = [
        serde_json::json!({"type":"session","version":3,"id":"pi-live-1","timestamp":"2026-01-01T10:00:00Z","cwd":workspace_dir}),
        serde_json::json!({"type":"message","id":"u1","timestamp":"2026-01-01T10:00:01Z","message":{"role":"user","content":"draw a snow dog"}}),
        serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"assistant","content":[{"type":"toolCall","name":"patele_chat_send_file","arguments":{"path":source.to_string_lossy(),"caption":"snow dog"}},{"type":"text","text":"sent"}]}}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(bucket.join("2026-01-01T10-00-00_pi-live-1.jsonl"), body).unwrap();

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "other", &other_dir);
    gateway.enable_project_creation(paths.clone());
    let previous = std::env::var("PI_CODING_AGENT_DIR").ok();
    std::env::set_var("PI_CODING_AGENT_DIR", &pi_root);
    let listed = gateway.list_history_sessions("demo");
    match previous {
        Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
        None => std::env::remove_var("PI_CODING_AGENT_DIR"),
    }
    assert_eq!(listed.len(), 1);
    let sid = listed[0].sid.clone();
    // Simulate a live transcript whose final text was mirrored but whose
    // chat_send_file media row is missing (the resumed-session reply-target
    // regression): keep the normal turn, mark v2 as already migrated.
    let live_turn = patele_harness::execution::turns_mirror::TurnRecord {
        turn_id: format!("{sid}-1"),
        exec_turn_id: None,
        continues_exec_turn: None,
        ts: chrono::Utc::now(),
        vendor: "pi".into(),
        role: String::new(),
        user: "draw a snow dog".into(),
        assistant: "sent".into(),
        conclusion: None,
        usage: serde_json::Value::Null,
        status: None,
        tool_calls: Vec::new(),
        attachments: Vec::new(),
        outcome: None,
        error_kind: None,
        error: None,
    };
    let chat_dir = workspace_dir.join(".patele").join("chat").join(&sid);
    let _ = std::fs::remove_file(chat_dir.join("pi-import-v3"));
    std::fs::write(
        turns_jsonl_path(&workspace_dir, &sid),
        serde_json::to_string(&live_turn).unwrap() + "\n",
    )
    .unwrap();

    let previous = std::env::var("PI_CODING_AGENT_DIR").ok();
    std::env::set_var("PI_CODING_AGENT_DIR", &pi_root);
    let again = gateway.list_history_sessions("demo");
    match previous {
        Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
        None => std::env::remove_var("PI_CODING_AGENT_DIR"),
    }
    assert_eq!(again.len(), 1);
    let turns = read_all_turns(&workspace_dir, &sid).unwrap();
    assert_eq!(
        turns.len(),
        2,
        "live turn kept + recovered media row: {turns:?}"
    );
    assert_eq!(turns[0].turn_id, format!("{sid}-1"));
    assert_eq!(turns[0].assistant, "sent");
    assert_eq!(turns[1].attachments.len(), 1);
    assert_eq!(turns[1].attachments[0].name, "snow_dog_walk.png");
    assert!(crate::transport::project_uploads_dir(&workspace_dir)
        .join(&turns[1].attachments[0].id)
        .is_file());
    assert!(chat_dir.join("pi-import-v3").is_file());
}

fn title_sync_meta(sid: &str, slug: &str) -> SessionMeta {
    SessionMeta {
        model_pinned_generation: None,
        mode: None,
        tool_face: None,
        managed_by: Default::default(),
        stopped_at: None,
        sid: sid.into(),
        slug: slug.into(),
        vendor: AgentVendor::Pi,
        protocol: SessionProtocol::StreamJson,
        role: String::new(),
        permission_mode: PermissionMode::Skip,
        owner: "user:web-api".into(),
        vendor_uuid: format!("patele-{sid}"),
        model: None,
        observed_model: None,
        effort: None,
        host: "local".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        last_active: "2026-01-01T00:00:00Z".into(),
        origin: SessionOrigin::Patele,
        title: None,
        title_source: None,
        title_updated_at: None,
        turn_count: 0,
        cost_usd: None,
        tokens_total: None,
        role_sha: None,
        trigger: None,
        parent_sid: None,
        spawned_by_role: None,
        delegation_depth: 0,
    }
}

fn write_pi_state_sidecar(cwd: &std::path::Path, sid: &str, transcript: &std::path::Path) {
    let dir = cwd.join(".patele").join("chat").join(sid);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("pi-state.json"),
        serde_json::json!({ "sessionId": format!("patele-{sid}"), "sessionFile": transcript })
            .to_string(),
    )
    .unwrap();
}

/// Title sync across the two front ends: a `/name` typed in the Pi CLI reaches
/// the history list (and meta.json), and an explicit patele rename is mirrored
/// into the Pi transcript even when the session is stopped (no live body to
/// push an RPC to). The second pass is a no-op.
#[tokio::test]
async fn history_list_syncs_session_titles_between_pi_and_patele() {
    let alpha_dir = tempfile::TempDir::new().unwrap();
    let cwd = alpha_dir.path();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", cwd);

    // s1 — renamed in Pi: the transcript carries a newer `session_info`.
    let pi_file = cwd.join("pi-s1.jsonl");
    let body = [
        serde_json::json!({"type":"session","version":3,"id":"patele-s1","timestamp":"2026-01-01T00:00:00Z","cwd":cwd}),
        serde_json::json!({"type":"session_info","id":"aaaa1111","parentId":null,"timestamp":"2026-02-01T00:00:00.000Z","name":"renamed in pi"}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&pi_file, body + "\n").unwrap();
    let mut m1 = title_sync_meta("s1", "alpha");
    m1.title = Some("old web title".into());
    m1.title_source = Some(TitleSource::User);
    m1.title_updated_at = Some("2026-01-01T00:00:00Z".into());
    write_session_meta(cwd, &m1).unwrap();
    write_pi_state_sidecar(cwd, "s1", &pi_file);

    // s2 — renamed in patele while stopped; Pi's transcript has no name yet.
    let pi_file2 = cwd.join("pi-s2.jsonl");
    let body2 = [
        serde_json::json!({"type":"session","version":3,"id":"patele-s2","timestamp":"2026-01-01T00:00:00Z","cwd":cwd}),
        serde_json::json!({"type":"message","id":"leaf2222","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"hi"}}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&pi_file2, body2 + "\n").unwrap();
    let mut m2 = title_sync_meta("s2", "alpha");
    m2.title = Some("web rename".into());
    m2.title_source = Some(TitleSource::User);
    m2.title_updated_at = Some("2026-03-01T00:00:00Z".into());
    write_session_meta(cwd, &m2).unwrap();
    write_pi_state_sidecar(cwd, "s2", &pi_file2);

    let listed = gateway.list_history_sessions("alpha");
    let s1 = listed.iter().find(|m| m.sid == "s1").expect("s1 listed");
    let s2 = listed.iter().find(|m| m.sid == "s2").expect("s2 listed");
    assert_eq!(s1.title.as_deref(), Some("renamed in pi"));
    assert_eq!(s2.title.as_deref(), Some("web rename"));

    // Pi's transcript now carries the patele-side name, and its own parser
    // sees it.
    let recorded = patele_harness::execution::pi_sessions::latest_pi_session_name(&pi_file2)
        .expect("session_info appended");
    assert_eq!(recorded.name.as_deref(), Some("web rename"));
    assert_eq!(
        patele_harness::execution::pi_sessions::parse_pi_session_file(&pi_file2)
            .unwrap()
            .title
            .as_deref(),
        Some("web rename")
    );

    // meta.json on disk holds the reconciled title + stamp.
    let on_disk = read_session_meta(cwd, "s1").unwrap();
    assert_eq!(on_disk.title.as_deref(), Some("renamed in pi"));
    assert_eq!(
        on_disk.title_updated_at.as_deref(),
        Some("2026-02-01T00:00:00.000Z")
    );

    // A second listing appends nothing more (no duplicate session_info lines).
    let before = std::fs::read_to_string(&pi_file2).unwrap();
    let again = gateway.list_history_sessions("alpha");
    assert_eq!(std::fs::read_to_string(&pi_file2).unwrap(), before);
    assert_eq!(
        again
            .iter()
            .find(|m| m.sid == "s2")
            .unwrap()
            .title
            .as_deref(),
        Some("web rename")
    );
}

/// A rename typed in the Pi CLI reaches a LIVE session's title too: the web
/// list route calls `reconcile_session_titles`, and `session_views()` then
/// shows Pi's name.
#[tokio::test]
async fn live_session_title_syncs_from_the_pi_transcript() {
    let alpha_dir = tempfile::TempDir::new().unwrap();
    let cwd = alpha_dir.path();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", cwd);
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;

    let transcript = cwd.join("pi-live.jsonl");
    let stamp = (chrono::Utc::now() + chrono::Duration::seconds(60))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let body = [
        serde_json::json!({"type":"session","version":3,"id":format!("patele-{sid}"),"timestamp":"2026-01-01T00:00:00Z","cwd":cwd}),
        serde_json::json!({"type":"session_info","id":"bbbb2222","parentId":null,"timestamp":stamp,"name":"live pi rename"}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&transcript, body + "\n").unwrap();
    write_pi_state_sidecar(cwd, &sid, &transcript);
    let mut meta = title_sync_meta(&sid, "alpha");
    let existing = read_session_meta(cwd, &sid).unwrap();
    meta.created_at = existing.created_at.clone();
    meta.last_active = existing.last_active.clone();
    meta.vendor_uuid = existing.vendor_uuid.clone();
    write_session_meta(cwd, &meta).unwrap();
    gateway.session_catalog.insert(cwd, &meta);

    assert_eq!(gateway.reconcile_session_titles("alpha"), 1);
    let view = gateway
        .session_views()
        .into_iter()
        .find(|v| v.sid == sid)
        .expect("live view");
    assert_eq!(
        view.title.as_deref(),
        Some("live pi rename"),
        "the live rail must show Pi's name"
    );
    assert_eq!(
        read_session_meta(cwd, &sid).unwrap().title.as_deref(),
        Some("live pi rename")
    );
    // Nothing left to reconcile.
    assert_eq!(gateway.reconcile_session_titles("alpha"), 0);
}

/// A turn appended to a patele session's Pi transcript from the CLI (`pi
/// --resume` / `pi-bolt`) reaches `turns.jsonl` on the next refresh, while
/// patele's own web turns are never imported a second time.
#[tokio::test]
async fn pi_cli_appended_turns_are_imported_on_refresh_without_duplicating_web_turns() {
    use patele_harness::execution::turns_mirror::{
        append_turn, chat_dir, read_all_turns, TurnRecord,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let cwd = tmp.path();
    let transcript = cwd.join("patele-s1.jsonl");
    let entry = |kind: &str| -> serde_json::Value { serde_json::json!({ "type": kind }) };
    // Header + the web turn (prompt + reply) the patele mirror already holds.
    let mut lines: Vec<String> = vec![
        serde_json::json!({
            "type":"session","version":3,"id":"patele-s1","timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd
        })
        .to_string(),
        serde_json::json!({
            "type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z",
            "message":{"role":"user","content":[{"type":"text","text":"web prompt"}],"timestamp":1000}
        })
        .to_string(),
        serde_json::json!({
            "type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02.000Z",
            "message":{"role":"assistant","content":[{"type":"text","text":"web reply"}],"provider":"anthropic","model":"m1","stopReason":"stop"}
        })
        .to_string(),
    ];
    let _ = entry;
    std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();

    let mut meta = title_sync_meta("s1", "alpha");
    meta.created_at = "2026-01-01T00:00:00Z".into();
    meta.last_active = "2026-01-01T00:00:00Z".into();
    meta.turn_count = 0;
    write_session_meta(cwd, &meta).unwrap();
    write_pi_state_sidecar(cwd, "s1", &transcript);

    let row = |id: &str, at: &str, user: &str, assistant: &str| TurnRecord {
        turn_id: id.to_string(),
        exec_turn_id: None,
        continues_exec_turn: None,
        ts: chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .with_timezone(&chrono::Utc),
        vendor: "pi".into(),
        role: String::new(),
        user: user.to_string(),
        assistant: assistant.to_string(),
        conclusion: None,
        usage: serde_json::Value::Null,
        status: None,
        tool_calls: Vec::new(),
        attachments: Vec::new(),
        outcome: None,
        error_kind: None,
        error: None,
    };
    // patele wrote its prompt row + answer row for the web turn.
    append_turn(
        cwd,
        "s1",
        &row("input-1", "2026-01-01T00:00:01Z", "web prompt", ""),
    )
    .unwrap();
    append_turn(
        cwd,
        "s1",
        &row("s1-1", "2026-01-01T00:00:02Z", "", "web reply"),
    )
    .unwrap();

    // Nothing appended on the Pi side yet → nothing imported.
    assert_eq!(ensure_adopted_turns(cwd, "s1", &mut meta).imported_turns, 0);
    assert_eq!(read_all_turns(cwd, "s1").unwrap().len(), 2);

    // The user resumes the same session in the Pi CLI and types a turn.
    let append_cli_turn = |lines: &mut Vec<String>,
                           parent: &str,
                           id: &str,
                           user: &str,
                           reply: &str,
                           at: &str| {
        lines.push(
            serde_json::json!({
                "type":"message","id":format!("u-{id}"),"parentId":parent,
                "timestamp":at,
                "message":{"role":"user","content":[{"type":"text","text":user}],"timestamp":2000}
            })
            .to_string(),
        );
        lines.push(
                serde_json::json!({
                    "type":"message","id":format!("a-{id}"),"parentId":format!("u-{id}"),
                    "timestamp":at,
                    "message":{"role":"assistant","content":[{"type":"text","text":reply}],"provider":"anthropic","model":"m1","stopReason":"stop"}
                })
                .to_string(),
            );
    };
    append_cli_turn(
        &mut lines,
        "a1",
        "2",
        "cli prompt",
        "cli reply",
        "2026-01-02T00:00:00.000Z",
    );
    std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();

    let report = ensure_adopted_turns(cwd, "s1", &mut meta);
    assert_eq!(report.imported_turns, 1);
    assert_eq!(
        report.latest_turn_ts.map(|ts| ts.to_rfc3339()),
        Some("2026-01-02T00:00:00+00:00".to_string())
    );
    let rows = read_all_turns(cwd, "s1").unwrap();
    assert_eq!(rows.len(), 3, "web rows + imported CLI turn: {rows:?}");
    let imported = rows.last().unwrap();
    assert_eq!(imported.turn_id, "s1-pi-import-1");
    assert_eq!(imported.user, "cli prompt");
    assert_eq!(imported.assistant, "cli reply");
    assert_eq!(imported.vendor, "pi");
    assert_eq!(imported.role, "");

    // Idempotent with the fingerprint cache in place…
    assert_eq!(ensure_adopted_turns(cwd, "s1", &mut meta).imported_turns, 0);
    // …and even when the sync state is lost (content matching still covers it).
    std::fs::remove_file(chat_dir(cwd, "s1").join("pi-sync.json")).unwrap();
    assert_eq!(ensure_adopted_turns(cwd, "s1", &mut meta).imported_turns, 0);
    assert_eq!(read_all_turns(cwd, "s1").unwrap().len(), 3);

    // A second CLI append is picked up as well (transcript fingerprint moved).
    append_cli_turn(
        &mut lines,
        "a-2",
        "3",
        "second cli prompt",
        "second reply",
        "2026-01-03T00:00:00.000Z",
    );
    std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();
    let report = ensure_adopted_turns(cwd, "s1", &mut meta);
    assert_eq!(report.imported_turns, 1);
    let rows = read_all_turns(cwd, "s1").unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows.last().unwrap().user, "second cli prompt");
}

/// The history listing (`list_history_sessions`, what a web refresh calls)
/// syncs the mirror and folds the imported activity into the session meta —
/// turn count, last_active (rail ordering) and a first-turn auto title.
#[tokio::test]
async fn history_list_syncs_pi_cli_turns_and_updates_meta_bookkeeping() {
    use patele_harness::execution::turns_mirror::read_all_turns;

    let tmp = tempfile::TempDir::new().unwrap();
    let cwd = tmp.path();
    let transcript = cwd.join("patele-s1.jsonl");
    let lines = [
        serde_json::json!({
            "type":"session","version":3,"id":"patele-s1","timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd
        }),
        serde_json::json!({
            "type":"message","id":"u1","parentId":null,"timestamp":"2026-01-05T00:00:00.000Z",
            "message":{"role":"user","content":[{"type":"text","text":"started in the CLI"}],"timestamp":3000}
        }),
        serde_json::json!({
            "type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-05T00:00:01.000Z",
            "message":{"role":"assistant","content":[{"type":"text","text":"cli reply"}],"provider":"anthropic","model":"m1","stopReason":"stop"}
        }),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&transcript, lines + "\n").unwrap();

    let mut meta = title_sync_meta("s1", "alpha");
    meta.created_at = "2026-01-01T00:00:00Z".into();
    meta.last_active = "2026-01-01T00:00:00Z".into();
    meta.turn_count = 0;
    meta.title = None;
    write_session_meta(cwd, &meta).unwrap();
    write_pi_state_sidecar(cwd, "s1", &transcript);

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", cwd);
    let listed = gateway.list_history_sessions("alpha");
    let listed_meta = listed.iter().find(|m| m.sid == "s1").expect("s1 listed");
    assert_eq!(listed_meta.turn_count, 1);
    assert_eq!(
        listed_meta.last_active, "2026-01-05T00:00:00+00:00",
        "last_active follows the imported Pi turn (rail ordering)"
    );
    assert_eq!(listed_meta.title.as_deref(), Some("started in the CLI"));
    let rows = read_all_turns(cwd, "s1").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user, "started in the CLI");
    assert_eq!(rows[0].assistant, "cli reply");
    // Persisted to meta.json too (a later load sees the same bookkeeping).
    let on_disk = read_session_meta(cwd, "s1").unwrap();
    assert_eq!(on_disk.turn_count, 1);
    assert_eq!(on_disk.last_active, "2026-01-05T00:00:00+00:00");
    // A second listing imports nothing new.
    let again = gateway.list_history_sessions("alpha");
    assert_eq!(again.iter().find(|m| m.sid == "s1").unwrap().turn_count, 1);
    assert_eq!(read_all_turns(cwd, "s1").unwrap().len(), 1);
}

// ── multi-endpoint single-writer guard (external pi/pi-bolt CLI) ────────────

struct FakePiBoltCli {
    child: std::process::Child,
}

impl FakePiBoltCli {
    /// A real process whose `/proc/<pid>/cmdline` looks like `pi-bolt
    /// --session <file>` — an external CLI holding the session.
    fn spawn(project: &std::path::Path, session_file: &std::path::Path) -> Self {
        let child = std::process::Command::new("bash")
            .arg("-c")
            .arg("exec -a pi-bolt python3 -c 'import time; time.sleep(30)' --session \"$1\"")
            .arg("bash")
            .arg(session_file)
            .current_dir(project)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn fake pi-bolt CLI");
        Self { child }
    }
}

impl Drop for FakePiBoltCli {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_external_holder(cwd: &std::path::Path, sid: &str, vendor_uuid: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if external_pi_cli_holder(cwd, sid, vendor_uuid).is_some() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("external holder was not detected in time");
}

fn wait_for_no_external_holder(cwd: &std::path::Path, sid: &str, vendor_uuid: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if external_pi_cli_holder(cwd, sid, vendor_uuid).is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("external holder was not cleared in time");
}

fn session_with_transcript_fixture(
    cwd: &std::path::Path,
    sid: &str,
) -> (SessionMeta, std::path::PathBuf) {
    let transcript = cwd.join(format!("patele-{sid}.jsonl"));
    let lines = [
        serde_json::json!({
            "type":"session","version":3,"id":format!("patele-{sid}"),
            "timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd
        }),
        serde_json::json!({
            "type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z",
            "message":{"role":"user","content":[{"type":"text","text":"hi"}],"timestamp":1000}
        }),
        serde_json::json!({
            "type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02.000Z",
            "message":{"role":"assistant","content":[{"type":"text","text":"hello"}],"provider":"m","model":"m1","stopReason":"stop"}
        }),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&transcript, lines + "\n").unwrap();
    let mut meta = title_sync_meta(sid, "alpha");
    meta.vendor_uuid = format!("patele-{sid}");
    meta.created_at = "2026-01-01T00:00:00Z".into();
    meta.last_active = "2026-01-01T00:00:00Z".into();
    write_session_meta(cwd, &meta).unwrap();
    write_pi_state_sidecar(cwd, sid, &transcript);
    (meta, transcript)
}

/// While an external pi-bolt CLI holds the transcript, patele refuses to
/// rebuild/resume the session — a second body would fork the append-only
/// transcript. Once the CLI exits, the same call proceeds.
#[tokio::test]
async fn external_pi_cli_blocks_resume_and_delete_until_it_exits() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cwd = tmp.path();
    let (meta, transcript) = session_with_transcript_fixture(cwd, "s1");
    let external = FakePiBoltCli::spawn(cwd, &transcript);
    wait_for_external_holder(cwd, "s1", &meta.vendor_uuid);

    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", cwd);
    let reply_to = ChatKey::new("web", "web-api", "web-api");

    // Resume/rebuild refused with the typed conflict error.
    let err = match gateway.plan_session_rebuild("alpha", cwd.to_path_buf(), &meta, &reply_to) {
        Ok(_) => panic!("expected the external-holder guard to refuse the rebuild"),
        Err(err) => err,
    };
    let typed = err
        .downcast_ref::<GatewayRequestError>()
        .expect("typed gateway error");
    assert_eq!(typed.error_code(), "external_session_active");
    assert!(err.to_string().contains("pi/pi-bolt"), "{err}");

    // Delete is refused too (and touches nothing on disk).
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    let err = Gateway::delete_session_shared(&gateway, "s1")
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<GatewayRequestError>()
            .map(GatewayRequestError::error_code),
        Some("external_session_active")
    );
    assert!(
        transcript.is_file(),
        "refused delete must leave the transcript"
    );
    assert!(
        cwd.join(".patele/chat/s1/meta.json").is_file(),
        "refused delete must leave the session chat dir"
    );

    // CLI exits → the guard lifts and delete now removes BOTH sides: the
    // patele chat dir and the Pi native transcript (so `pi --resume` no
    // longer lists the deleted session).
    drop(external);
    wait_for_no_external_holder(cwd, "s1", &meta.vendor_uuid);
    Gateway::delete_session_shared(&gateway, "s1")
        .await
        .expect("delete after CLI exits");
    assert!(!transcript.exists(), "delete removes the Pi transcript");
    assert!(!cwd.join(".patele/chat/s1").exists());
    let tombstones =
        std::fs::read_to_string(cwd.join(".patele/deleted-pi-sessions.json")).unwrap_or_default();
    assert!(
        tombstones.contains("patele-s1"),
        "deleted id tombstoned: {tombstones}"
    );
}

/// A live patele session refuses a web/MCP turn while an external pi-bolt CLI
/// is writing the same transcript (single writer), and accepts it again after
/// the CLI exits.
#[tokio::test]
async fn external_pi_cli_blocks_turn_submit_while_it_runs() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cwd = tmp.path();
    let transcript = cwd.join("patele-s1.jsonl");
    std::fs::write(
        &transcript,
        serde_json::json!({
            "type":"session","version":3,"id":"patele-s1",
            "timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", cwd);
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    write_pi_state_sidecar(cwd, &sid, &transcript);
    let vendor_uuid = title_sync_meta(&sid, "alpha").vendor_uuid;
    // The catalog meta's vendor_uuid does not matter for path-based matching,
    // but keep the guard lookup consistent.
    let external = FakePiBoltCli::spawn(cwd, &transcript);
    wait_for_external_holder(cwd, &sid, &vendor_uuid);

    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    let err = Gateway::submit_to_sid_shared(
        Arc::clone(&gateway),
        &sid,
        "hello".into(),
        GatewayDeadline::start(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<GatewayRequestError>()
            .map(GatewayRequestError::error_code),
        Some("external_session_active"),
        "{err:#}"
    );

    drop(external);
    wait_for_no_external_holder(cwd, &sid, &vendor_uuid);
    Gateway::submit_to_sid_shared(
        Arc::clone(&gateway),
        &sid,
        "hello".into(),
        GatewayDeadline::start(),
    )
    .await
    .expect("submit after the external CLI exits");
}

/// A CLI turn that is still streaming (its user line is already in the
/// transcript, the assistant line is not yet) is NOT imported as an
/// empty-answer row; once the assistant line lands the complete turn is
/// imported exactly once.
#[test]
fn pi_cli_turn_still_streaming_waits_then_imports_once_complete() {
    use patele_harness::execution::turns_mirror::read_all_turns;

    let tmp = tempfile::TempDir::new().unwrap();
    let cwd = tmp.path();
    let transcript = cwd.join("patele-s1.jsonl");
    let header = serde_json::json!({
        "type":"session","version":3,"id":"patele-s1",
        "timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd
    })
    .to_string();
    let user_entry = serde_json::json!({
        "type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z",
        "message":{"role":"user","content":[{"type":"text","text":"cli prompt"}],"timestamp":1000}
    })
    .to_string();
    let assistant_entry = serde_json::json!({
        "type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:05.000Z",
        "message":{"role":"assistant","content":[{"type":"text","text":"cli reply"}],"provider":"m","model":"m1","stopReason":"stop"}
    })
    .to_string();
    std::fs::write(&transcript, format!("{header}\n")).unwrap();

    let mut meta = title_sync_meta("s1", "alpha");
    meta.vendor_uuid = "patele-s1".into();
    meta.created_at = "2026-01-01T00:00:00Z".into();
    meta.last_active = "2026-01-01T00:00:00Z".into();
    meta.turn_count = 0;
    write_session_meta(cwd, &meta).unwrap();
    write_pi_state_sidecar(cwd, "s1", &transcript);

    // Mid-turn: only the user line exists → nothing imported, no empty row.
    std::fs::write(&transcript, format!("{header}\n{user_entry}\n")).unwrap();
    let report = ensure_adopted_turns(cwd, "s1", &mut meta);
    assert_eq!(report.imported_turns, 0, "mid-turn must not import");
    assert!(read_all_turns(cwd, "s1").unwrap().is_empty());

    // Assistant line lands → the complete turn is imported once.
    std::fs::write(
        &transcript,
        format!("{header}\n{user_entry}\n{assistant_entry}\n"),
    )
    .unwrap();
    let report = ensure_adopted_turns(cwd, "s1", &mut meta);
    assert_eq!(report.imported_turns, 1);
    let rows = read_all_turns(cwd, "s1").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user, "cli prompt");
    assert_eq!(rows[0].assistant, "cli reply");

    // A second sync imports nothing twice.
    let report = ensure_adopted_turns(cwd, "s1", &mut meta);
    assert_eq!(report.imported_turns, 0);
    assert_eq!(read_all_turns(cwd, "s1").unwrap().len(), 1);
}

/// A resident patele body whose Pi transcript gained turns from an external
/// `pi`/`pi-bolt` CLI is stale: the next submit reconciles the mirror, imports
/// the CLI turns and RELEASES the stale child (new generation) so the turn runs
/// on a context resumed from the updated transcript — never on a stale leaf
/// that would fork the session.
#[tokio::test]
async fn live_body_is_released_and_resumed_when_cli_appended_to_the_transcript() {
    use patele_harness::execution::turns_mirror::read_all_turns;

    let tmp = tempfile::TempDir::new().unwrap();
    let cwd = tmp.path();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake, "alpha", cwd);
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let before_generation = gateway.sessions.get(&sid).unwrap().generation;

    // The session's Pi transcript: one turn the user typed in the Pi CLI.
    let transcript = cwd.join(format!("patele-{sid}.jsonl"));
    let lines = [
        serde_json::json!({
            "type":"session","version":3,"id":format!("patele-{sid}"),
            "timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd
        }),
        serde_json::json!({
            "type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z",
            "message":{"role":"user","content":[{"type":"text","text":"cli prompt"}],"timestamp":1000}
        }),
        serde_json::json!({
            "type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02.000Z",
            "message":{"role":"assistant","content":[{"type":"text","text":"cli reply"}],"provider":"m","model":"m1","stopReason":"stop"}
        }),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&transcript, lines + "\n").unwrap();
    let sidecar_dir = cwd.join(".patele/chat").join(&sid);
    std::fs::create_dir_all(&sidecar_dir).unwrap();
    std::fs::write(
        sidecar_dir.join("pi-state.json"),
        serde_json::json!({"sessionId": format!("patele-{sid}"), "sessionFile": transcript})
            .to_string(),
    )
    .unwrap();

    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    Gateway::submit_to_sid_shared(
        Arc::clone(&gateway),
        &sid,
        "from web".into(),
        GatewayDeadline::start(),
    )
    .await
    .expect("submit after reconciling the CLI turn");

    // The CLI turn landed in the mirror exactly once.
    let rows = read_all_turns(cwd, &sid).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row.user == "cli prompt" && row.assistant == "cli reply")
            .count(),
        1,
        "CLI turn imported once: {rows:?}"
    );
    // The stale resident body was released and the session cold-resumed fresh.
    let generation = gateway
        .lock()
        .await
        .sessions
        .get(&sid)
        .map(|session| session.generation);
    assert!(
        generation.is_some_and(|generation| generation > before_generation),
        "stale body released + re-resumed (before {before_generation}, after {generation:?})"
    );
}

/// Streaming assistant text deltas: `ItemUpdated{AgentMessage}` becomes a
/// web-only `GatewayEventKind::Delta` on the broadcast fan-out (never on the
/// IM delivery mpsc, never in turns.jsonl); the final `ItemCompleted` still
/// produces the authoritative `Answer` afterwards.
#[tokio::test]
async fn streaming_deltas_are_broadcast_only_and_never_mirrored_to_turns() {
    use patele_harness::execution::turns_mirror::read_all_turns;
    use patele_harness::{ThreadItem, ThreadItemDetails};

    let tmp = tempfile::TempDir::new().unwrap();
    let fake = Arc::new(FakeAdapter::new(AgentVendor::Pi));
    let mut gateway = Gateway::new(fake.clone(), "alpha", tmp.path());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    gateway.set_event_sink(tx);
    let mut broadcast = gateway.subscribe_events();
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    let identity = gateway.sessions[&sid].thread.identity.clone();

    for delta in ["hel", "lo"] {
        fake.events.lock().await.push_back((
            identity.clone(),
            ThreadEvent::ItemUpdated {
                item: ThreadItem {
                    id: format!("{sid}-stream"),
                    details: ThreadItemDetails::AgentMessage(delta.to_string()),
                },
            },
        ));
    }
    fake.wake(&identity);

    let mut deltas = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while deltas.len() < 2 {
            let ev = broadcast.recv().await.expect("broadcast event");
            if matches!(ev.kind, GatewayEventKind::Delta) {
                assert_eq!(ev.sid.as_deref(), Some(sid.as_str()));
                deltas.push(ev.content);
            }
        }
    })
    .await
    .expect("two delta frames broadcast");
    assert_eq!(deltas, vec!["hel".to_string(), "lo".to_string()]);

    // The IM delivery leg (mpsc) must never see a Delta event.
    while let Ok(ev) = rx.try_recv() {
        assert!(
            !matches!(ev.kind, GatewayEventKind::Delta),
            "Delta must be broadcast-only, not delivered to IM: {ev:?}"
        );
    }
    // Deltas are display-only: nothing lands in turns.jsonl.
    let rows = read_all_turns(tmp.path(), &sid).unwrap();
    assert!(
        rows.iter().all(|row| !row.assistant.contains("hel")),
        "delta text must not be mirrored into turns: {rows:?}"
    );
}

/// Web model switch → persisted web default → next new web session keeps it;
/// existing session can switch backend (pi ↔ pi-bolt) preserving sid/model.
#[tokio::test]
async fn web_default_model_and_existing_session_backend_switch() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (paths, project_dir) = mirror_test_paths(&tmp);
    seed_owned_project(&paths, "alpha", None);
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter::new(vendor)) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let mut gateway = Gateway::new_with_factory(factory, "alpha", &project_dir);
    gateway.enable_project_creation(paths.clone());
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    assert_eq!(
        patele_harness::read_session_meta(&project_dir, &sid)
            .unwrap()
            .model,
        None,
        "no explicit model and no web default yet"
    );

    // Seed an OLD observed status.json (the retired thread's observation).
    patele_harness::execution::session_status::write_status_file(
        &project_dir,
        &sid,
        &patele_harness::ThreadStatus {
            model: Some("old/model".to_string()),
            generation: Some(1),
            ..Default::default()
        },
    );
    // A model switch in the web console persists a per-identity web default
    // (the web route records it; `persist_model_pick` records the session).
    gateway
        .persist_model_pick(&sid, "acme/web-picked", Some(1))
        .unwrap();
    // `persist_model_pick` also mirrors the pick into status.json, so a later
    // resume cannot be outranked by the retired thread's observation.
    assert_eq!(
        patele_harness::execution::session_status::read_status_file(&project_dir, &sid)
            .and_then(|status| status.model)
            .as_deref(),
        Some("acme/web-picked")
    );
    patele_harness::model_catalog::record_web_default_model_in(
        &paths.root,
        "user:web-api",
        "pi",
        Some("acme/web-picked"),
    )
    .unwrap();
    assert_eq!(
        patele_harness::model_catalog::load_web_default_model_in(&paths.root, "user:web-api", "pi")
            .as_deref(),
        Some("acme/web-picked")
    );
    // A pick by another identity must not leak into this user's default.
    assert_eq!(
        patele_harness::model_catalog::load_web_default_model_in(&paths.root, "user:bob", "pi"),
        None
    );

    // The next new web session (no explicit model) inherits it.
    let sid2 = gateway
        .create_session_api_tuned(
            "alpha".into(),
            String::new(),
            AgentVendor::Pi,
            PermissionMode::Skip,
            SessionProtocol::StreamJson,
            "web-api".into(),
            SpawnTuning::default(),
        )
        .await
        .unwrap()
        .sid;
    assert_eq!(
        patele_harness::read_session_meta(&project_dir, &sid2)
            .unwrap()
            .model
            .as_deref(),
        Some("acme/web-picked"),
        "new session keeps the model switched in web"
    );

    // Live session switches backend Pi → PiBolt, preserving sid + model.
    // Stub vendor availability so the test does not depend on pi-bolt being
    // installed on the host running the suite.
    gateway.set_local_vendor_availability_for_tests(
        patele_core::AGENT_PROBE_SPECS
            .iter()
            .map(|spec| patele_core::VendorAvailability {
                vendor: spec.vendor,
                harness_id: spec.harness_id,
                installed: true,
                version: Some("test stub".into()),
            })
            .collect(),
    );
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    let switched = Gateway::set_session_vendor_shared(
        Arc::clone(&gateway),
        &sid,
        AgentVendor::PiBolt,
        GatewayDeadline::start(),
    )
    .await
    .expect("live backend switch");
    assert_eq!(switched.vendor, "pi-bolt");
    assert!(
        switched.applied,
        "resident body respawned on the new backend"
    );
    assert_eq!(
        gateway.lock().await.sessions.get(&sid).map(|s| s.vendor),
        Some(AgentVendor::PiBolt)
    );
    let meta = patele_harness::read_session_meta(&project_dir, &sid).unwrap();
    assert_eq!(meta.vendor, AgentVendor::PiBolt);
    assert_eq!(meta.model.as_deref(), Some("acme/web-picked"));

    // Stopped session records the backend choice for the next resume.
    gateway
        .lock()
        .await
        .stop_session_detached(&sid)
        .await
        .unwrap();
    let switched = Gateway::set_session_vendor_shared(
        Arc::clone(&gateway),
        &sid,
        AgentVendor::Pi,
        GatewayDeadline::start(),
    )
    .await
    .expect("stopped backend switch");
    assert_eq!(switched.vendor, "pi");
    assert!(!switched.applied);
    assert_eq!(
        patele_harness::read_session_meta(&project_dir, &sid)
            .unwrap()
            .vendor,
        AgentVendor::Pi
    );
}
