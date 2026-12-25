use mira_core::confidence::Severity;
use mira_core::review::{Config, Pass, Plan};
use std::cell::Cell;
use std::future::{pending, poll_fn};
use std::task::{Context, Poll, Waker};

fn patch(path: &str) -> String {
    format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-before\n+after\n")
}

/// Only the review itself, without the security pass.
fn single_pass() -> Config {
    let mut config = Config::default();
    config.review.security_pass = false;
    config
}

fn three_chunks() -> Plan {
    let mut config = single_pass();
    config.review.max_concurrent_chunks = 2;
    config.llm.max_context_tokens = 2100;
    let diff = ["a.rs", "b.rs", "c.rs"].map(patch).concat();
    let plan = Plan::prepare(&diff, config, |_| 100).unwrap();
    assert_eq!(plan.requests().len(), 3);
    plan
}

#[test]
fn cancellation_drops_inflight_work_without_starting_queued_chunks() {
    struct Active<'a>(&'a Cell<usize>);
    impl Drop for Active<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }
    let started = Cell::new(0);
    let running = Cell::new(0);
    let mut review = Box::pin(three_chunks().execute(
        |_, _| async {
            started.set(started.get() + 1);
            running.set(running.get() + 1);
            let _guard = Active(&running);
            pending().await
        },
        None,
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(review.as_mut().poll(&mut cx).is_pending());
    assert_eq!(running.get(), 2);
    drop(review);
    assert_eq!(running.get(), 0);
    assert_eq!(started.get(), 2);
}

#[test]
fn slow_first_response_does_not_block_the_third_or_mix_up_coverage() {
    let wake_first = std::cell::RefCell::new(None::<Waker>);
    let third_started = Cell::new(false);
    let mut review = Box::pin(three_chunks().execute(
        |index, _| {
            let wake_first = &wake_first;
            let third_started = &third_started;
            poll_fn(move |cx| {
                if index == 0 && !third_started.get() {
                    wake_first.replace(Some(cx.waker().clone()));
                    return Poll::Pending;
                }
                if index == 2 {
                    third_started.set(true);
                    wake_first.take().unwrap().wake();
                }
                Poll::Ready(Ok((index != 1).then(|| "{}".to_string())))
            })
        },
        None,
    ));
    let mut cx = Context::from_waker(Waker::noop());
    let mut result = review.as_mut().poll(&mut cx);
    if result.is_pending() {
        result = review.as_mut().poll(&mut cx);
    }
    let Poll::Ready(Ok(outcome)) = result else {
        panic!("stalled behind the first request")
    };
    assert_eq!(outcome.reviewed_paths, ["a.rs", "c.rs"]);
    assert_eq!(outcome.failed_paths, ["b.rs"]);
    assert_eq!(outcome.failed_chunks, 1);
    assert!(outcome.summary.contains("1 of 3 chunks failed"));
}

#[test]
fn sensitive_file_wins_a_tight_diff_budget() {
    let mut cfg = single_pass();
    cfg.review.max_diff_size = 40;
    let plan = Plan::prepare(
        &(patch("docs/example.rs") + &patch("auth/service.rs")),
        cfg,
        |_| 1,
    )
    .unwrap();
    let outcome = plan.finish(vec![Some("{}".into())], None).unwrap();
    assert_eq!(outcome.reviewed_paths, ["auth/service.rs"]);
    assert_eq!(outcome.skipped_paths, ["docs/example.rs"]);
}

#[test]
fn redact_known_credentials_before_the_transport_sees_messages() {
    let diff = patch("settings.py").replace("after", r#"password = "synthetic-secret""#);
    let plan = Plan::prepare(&diff, Config::default(), |_| 1).unwrap();
    let messages = plan.requests().next().unwrap().unwrap();
    let body = &messages.last().unwrap().content;
    assert!(!body.contains("synthetic-secret"));
    assert!(body.contains("+password = \"[REDACTED]\""));
}

#[test]
fn later_rounds_tighten_filters_and_keep_high_confidence_bugs() {
    let reply = r#"{"comments":[
        {"path":"a.rs","line":1,"severity":"blocker","category":"bug","confidence":0.84},
        {"path":"a.rs","line":1,"severity":"warning","category":"logic","confidence":0.95},
        {"path":"a.rs","line":1,"severity":"suggestion","category":"other","confidence":0.99}
    ]}"#;
    for (round, count) in [(1, 3), (2, 2), (3, 1)] {
        let plan = Plan::prepare(
            &patch("a.rs"),
            Config {
                round,
                ..single_pass()
            },
            |_| 1,
        )
        .unwrap();
        let outcome = plan.finish(vec![Some(reply.into())], None).unwrap();
        assert_eq!(outcome.summary, "See the review comments for details.");
        assert_eq!(outcome.comments.len(), count);
        assert_eq!(outcome.has_blocker(), round < 3);
    }
}

#[test]
fn reject_truncated_hunks_and_invalid_limits() {
    assert!(
        Plan::prepare(
            "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-lost\n",
            Config::default(),
            |_| 1
        )
        .is_err()
    );
    let mut config = Config::default();
    config.review.max_concurrent_chunks = 0;
    assert!(Plan::prepare(&patch("x.rs"), config, |_| 1).is_err());
}

#[test]
fn a_server_can_move_the_review_future_between_worker_threads() {
    fn assert_send<T: Send + 'static>(_: T) {}
    assert_send(three_chunks().execute(|_, _| async { Ok(None) }, None));
}

#[test]
fn overlong_instructions_are_refused() {
    let mut config = Config::default();
    config.review.custom_instructions = Some(format!(" {} ", "é".repeat(4000)));
    assert!(Plan::prepare("", config.clone(), |_| 0).is_ok());
    config.review.custom_instructions = Some("é".repeat(4001));
    assert!(Plan::prepare("", config, |_| 0).is_err());
}

fn graded(verdicts: &str) -> (Result<(), &'static str>, Vec<String>, String) {
    let reply = r#"{"summary":"Three problems.","comments":[
        {"path":"a.rs","line":1,"severity":"blocker","category":"a","confidence":0.9,"title":"one"},
        {"path":"b.rs","line":1,"severity":"warning","category":"b","confidence":0.7,"title":"two"},
        {"path":"c.rs","line":1,"severity":"suggestion","category":"c","confidence":0.9,"title":"three"}
    ]}"#;
    let diff = ["a.rs", "b.rs", "c.rs"].map(patch).concat();
    let plan = Plan::prepare(&diff, single_pass(), |_| 1).unwrap();
    let critic = plan.critic().expect("on by default");
    let mut outcome = plan.finish(vec![Some(reply.into())], None).unwrap();
    assert_eq!(outcome.comments.len(), 3);
    let result = critic.apply(verdicts, &mut outcome);
    let titles = outcome.comments.into_iter().map(|c| c.title).collect();
    (result, titles, outcome.summary)
}

#[test]
fn self_check_keeps_only_supported_findings() {
    let all = ["one", "two", "three"];
    for (verdicts, kept) in [
        // Plausible needs a warning or worse and enough confidence.
        (
            r#"[{"index":0,"evidence":"plausible"},{"index":1,"evidence":"plausible"},{"index":2,"evidence":"plausible"}]"#,
            &all[..1],
        ),
        // Any order, with a missing and an unknown finding.
        (
            r#"[{"index":"2","evidence":"proven"},{"index":1,"evidence":"proven"},{"index":9,"evidence":"proven"}]"#,
            &all[1..],
        ),
        (
            r#"[{"evidence":"proven"},{"keep":true},{"evidence":"unsupported","keep":true}]"#,
            &all[..2],
        ),
        // Without an index, a missing verdict makes the order unreliable.
        (r#"[{"evidence":"proven"},{"evidence":"proven"}]"#, &[]),
    ] {
        let (result, titles, summary) = graded(&format!(r#"{{"verdicts":{verdicts}}}"#));
        assert!(result.is_ok());
        assert_eq!(titles, kept, "{verdicts}");
        assert_eq!(summary == "No issues found.", kept.is_empty());
    }
    for unusable in ["", "[]", "{}", r#"{"verdicts":[]}"#, r#"{"verdicts":"x"}"#] {
        let (result, titles, summary) = graded(unusable);
        assert!(result.is_err());
        assert_eq!(titles, all);
        assert_eq!(summary, "Three problems.");
    }
}

#[test]
fn a_scanned_secret_survives_the_self_check() {
    let key = ["AKIA", "ABCDEFGHIJKLMNOP"].concat();
    let diff = patch("a.rs").replace("after", &format!("key = {key}"));
    let reply = |title: &str, line: u64| {
        format!(
            r#"{{"comments":[{{"path":"a.rs","line":{line},"severity":"blocker","category":"security","confidence":0.95,"title":"{title}"}}]}}"#
        )
    };
    let verdict = r#"{"verdicts":[{"index":0,"evidence":"unsupported"}]}"#;
    let run = |diff: &str, reply: String| {
        let plan = Plan::prepare(diff, single_pass(), |_| 1).unwrap();
        let critic = plan.critic().unwrap();
        let mut outcome = plan.finish(vec![Some(reply)], None).unwrap();
        let messages = critic.messages(&outcome.comments);
        if messages.is_some() {
            critic.apply(verdict, &mut outcome).unwrap();
        }
        let titles: Vec<_> = outcome.comments.into_iter().map(|c| c.title).collect();
        (messages.is_some(), titles)
    };
    let found = "Hardcoded AWS access key in diff".to_string();
    assert_eq!(run(&diff, "{}".into()), (false, vec![found.clone()]));
    // Only the more certain finding for a line is left, and it stays exempt.
    assert_eq!(run(&diff, reply("Leak", 1)), (false, vec![found.clone()]));
    assert_eq!(run(&diff, reply("XSS", 1)), (false, vec!["XSS".into()]));
    let diff = format!("{diff}@@ -30 +30 @@\n-before\n+after\n");
    assert_eq!(run(&diff, reply("Wrong", 30)), (true, vec![found]));
}

#[test]
fn security_pass_reads_relevant_files_after_the_review() {
    let paths = |names: &[&str]| {
        let diff: String = names.iter().map(|name| patch(name)).collect();
        Plan::prepare(&diff, Config::default(), |_| 1).unwrap()
    };
    let plan = paths(&[
        "README.md",
        "api/login_test.py",
        "web/dist/x.js",
        "api/login.py",
    ]);
    let security = |plan: &Plan| {
        let mut passes = plan.passes();
        assert_eq!(passes.remove(0).0, Pass::Review);
        passes
    };
    let expected = |path: &str| vec![(Pass::Security, vec![path.to_owned()])];
    assert_eq!(security(&plan), expected("api/login.py"));
    // Nothing but documentation is still checked.
    let plan = paths(&["README.md"]);
    assert_eq!(security(&plan), expected("README.md"));
    assert_eq!(
        Plan::prepare("", Config::default(), |_| 1)
            .unwrap()
            .requests()
            .len(),
        0
    );
}

#[test]
fn security_findings_join_the_review() {
    let finding = |category: &str, line: usize, title: &str| {
        format!(
            r#"{{"path":"a.rs","line":{line},"severity":"suggestion","category":"{category}","confidence":0.9,"title":"{title}"}}"#
        )
    };
    let reply = format!(
        r#"{{"summary":"Not used.","comments":[{},{},{}]}}"#,
        finding("other", 1, "Open redirect"),
        finding("bug", 20, "Allows SQL injection"),
        finding("bug", 40, "Wrong fallback"),
    );
    let hunk = |n| format!("@@ -{n} +{n} @@\n-before\n+after\n");
    let diff = format!(
        "--- a/a.rs\n+++ b/a.rs\n{}{}{}",
        hunk(1),
        hunk(20),
        hunk(40)
    );
    let prepare = || Plan::prepare(&diff, Config::default(), |_| 1).unwrap();
    let outcome = prepare()
        .finish(vec![Some("{}".into()), Some(reply)], None)
        .unwrap();
    let found: Vec<_> = outcome
        .comments
        .iter()
        .map(|c| (c.category.as_str(), c.severity))
        .collect();
    assert_eq!(
        found,
        [
            ("security", Severity::Blocker),
            ("security", Severity::Warning),
            ("bug", Severity::Suggestion),
        ]
    );
    assert_eq!((outcome.total_chunks, outcome.failed_security), (1, 0));

    let outcome = prepare()
        .finish(vec![Some("{}".into()), None], None)
        .unwrap();
    assert_eq!((outcome.failed_chunks, outcome.failed_security), (0, 1));
    assert!(outcome.failed_paths.is_empty());
}

#[test]
fn dependency_pass_reads_changed_manifests_only() {
    let manifests = |diff: &str| {
        let mut config = single_pass();
        // Small limits leave manifests out of the review, not out of this pass.
        config.review.max_file_size = 60;
        let plan = Plan::prepare(diff, config, |_| 1).unwrap();
        let passes = plan.passes().into_iter();
        passes
            .filter(|(pass, _)| *pass == Pass::Dependency)
            .flat_map(|(_, paths)| paths)
            .collect::<Vec<_>>()
    };
    let large = patch("web/package.json").replace("after", &"x".repeat(80));
    let gone = "--- a/go.mod\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n";
    let diff = patch("a.rs") + &large + &patch("Cargo.toml") + &patch("composer.lock") + gone;
    let mut found = manifests(&diff);
    found.sort();
    assert_eq!(found, ["Cargo.toml", "web/package.json"]);
    assert!(manifests(&large).is_empty());
}

#[test]
fn only_new_package_versions_are_looked_up() {
    let added = |path: &str, old: &[&str], new: &[&str], rest: &[&str]| {
        let lines = |sign: &str, lines: &[&str]| -> String {
            lines.iter().map(|l| format!("{sign}{l}\n")).collect()
        };
        let diff = format!(
            "--- a/{path}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n{}{}{}",
            old.len() + rest.len(),
            new.len() + rest.len(),
            lines("-", old),
            lines("+", new),
            lines(" ", rest),
        );
        let content = lines("", new) + &lines("", rest);
        let plan = Plan::prepare(&diff, single_pass(), |_| 1).unwrap();
        assert_eq!(plan.manifests(), [path]);
        plan.added_packages(&[(path.into(), content)])
            .into_iter()
            .map(|p| format!("{} {} {}", p.ecosystem, p.name, p.version))
            .collect::<Vec<_>>()
    };
    let cargo = [
        "[dependencies]",
        r#"exact = "=1.2.3""#,
        r#"range = "1.2.3""#,
        r#"alias = { package = "real", version = "=2.0.0" }"#,
        r#"private = { version = "=1.0.0", registry = "work" }"#,
    ];
    assert_eq!(
        added("Cargo.toml", &[], &cargo, &[]),
        ["crates.io real 2.0.0", "crates.io exact 1.2.3"]
    );
    let npm = [
        r#"{"dependencies": {"#,
        r#""a": "1.0.0","#,
        r#""b": "^1.0.0""#,
    ];
    assert_eq!(added("package.json", &[], &npm, &["}}"]), ["npm a 1.0.0"]);
    let go = ["require (", "example.com/m v1.2.3 // indirect"];
    assert_eq!(
        added("go.mod", &[], &go, &[")"]),
        ["Go example.com/m v1.2.3"]
    );
    // Moving a line or changing its comment does not add a package.
    let requirements = |old, new| added("requirements.txt", &[old], &[new], &["b==1.0"]);
    assert_eq!(requirements("a==1.0", "a==1.1"), ["PyPI a 1.1"]);
    assert!(requirements("a==1.0", "a==1.0  # pinned").is_empty());
}
