use super::*;

fn verdict(file: &str, text: &str) -> Verdict {
    ScreenRules::agent(file).verdict(Screen { text, title: "" })
}

fn invalid(file: &str) -> InvalidRules {
    ScreenRules::none().add(file).expect_err("the file is refused")
}

fn named(verdict: Verdict) -> (&'static str, String) {
    match verdict {
        Verdict::Working { rule } => ("working", rule),
        Verdict::Blocked { rule } => ("blocked", rule),
        Verdict::Idle { rule } => ("idle", rule),
        Verdict::Covered { rule } => ("covered", rule),
        Verdict::NoMatch => ("none", String::new()),
    }
}

#[test]
fn the_rule_of_the_highest_priority_decides_and_the_first_of_equals() {
    let file = r#"
        id = "a"
        [[rules]]
        id = "low"
        state = "idle"
        contains = ["x"]
        [[rules]]
        id = "first"
        state = "blocked"
        priority = 5
        contains = ["x"]
        [[rules]]
        id = "second"
        state = "working"
        priority = 5
        contains = ["x"]
        [[rules]]
        id = "high"
        state = "working"
        priority = 9
        contains = ["y"]
    "#;
    assert_eq!(named(verdict(file, "x")), ("blocked", "first".to_owned()));
    assert_eq!(named(verdict(file, "x y")), ("working", "high".to_owned()));
    assert_eq!(verdict(file, "z"), Verdict::NoMatch);
}

#[test]
fn gates_combine() {
    let file = r#"
        id = "a"
        [[rules]]
        id = "r"
        state = "idle"
        contains = ["Both"]
        regex = ['(?m)^one$']
        line_regex = ['^two', 'three$']
        all = [{ contains = ["inner"] }]
        any = [{ contains = ["left"] }, { contains = ["right"] }]
        not = [{ contains = ["never"] }]
    "#;
    let screen = "both\none\ntwo\nthree\ninner\nRIGHT";
    assert_eq!(named(verdict(file, screen)).0, "idle");
    for missing in ["both", "one", "two", "three", "inner", "RIGHT"] {
        assert_eq!(verdict(file, &screen.replace(missing, "-")), Verdict::NoMatch, "{missing}");
    }
    assert_eq!(verdict(file, &format!("{screen}\nNEVER")), Verdict::NoMatch);
}

#[test]
fn rules_that_decide_nothing() {
    let file = r#"
        id = "a"
        [[rules]]
        id = "viewer"
        state = "unknown"
        priority = 2
        skip_state_update = true
        contains = ["transcript"]
        [[rules]]
        id = "unsure"
        state = "unknown"
        priority = 1
        contains = ["x"]
        [[rules]]
        id = "idle"
        state = "idle"
        contains = ["x"]
    "#;
    assert_eq!(named(verdict(file, "transcript")), ("covered", "viewer".to_owned()));
    assert_eq!(verdict(file, "x"), Verdict::NoMatch, "an unknown state hides the rules below it");
}

#[test]
fn a_rule_may_look_at_the_title() {
    let rules = ScreenRules::agent("id = 'a'\n[[rules]]\nid = 't'\nstate = 'working'\nregion = 'osc_title'\nregex = ['^\\S+ busy']");
    assert_eq!(named(rules.verdict(Screen { text: "", title: "* busy" })).0, "working");
    assert_eq!(rules.verdict(Screen { text: "* busy", title: "" }), Verdict::NoMatch);
}

#[test]
fn unusable_files_are_refused() {
    let rule = |body: &str| format!("id = 'a'\n[[rules]]\nid = 'r'\nstate = 'idle'\n{body}");
    assert!(matches!(invalid("id = "), InvalidRules::Format(_)));
    assert!(matches!(invalid(&rule("contains = ['x']\nsurprise = 1")), InvalidRules::Format(_)));
    assert!(matches!(invalid("id = 'a'\nmin_engine_version = 99"), InvalidRules::Engine(99)));
    let region = invalid(&rule("contains = ['x']\nregion = 'nowhere'"));
    assert_eq!(region.to_string(), r#"rule r: unknown region "nowhere""#);
    assert!(matches!(invalid(&rule("regex = ['(']")), InvalidRules::Regex { .. }));
    assert!(matches!(invalid(&rule("any = [{ all = [{ line_regex = ['('] }] }]")), InvalidRules::Regex { .. }));
    for body in ["", "not = [{ contains = ['x'] }]"] {
        assert!(matches!(invalid(&rule(body)), InvalidRules::MatchesAll(_)), "{body}");
    }
}

#[test]
fn a_harness_command_names_its_agent() {
    let rules = ScreenRules::bundled();
    for command in [
        "claude",
        "claude --dangerously-skip-permissions",
        "/opt/homebrew/bin/claude",
        "ANTHROPIC_MODEL=opus FOO_2= claude",
        "/usr/bin/env FOO=/a/b claude --resume",
        "claude-code",
        " codex resume",
    ] {
        assert!(rules.for_command(command).is_some(), "{command}");
    }
    for command in ["", "bash", "FOO=1", "env", "env FOO=1 bash", "my-claude", "bash -c claude", "=x claude"] {
        assert!(rules.for_command(command).is_none(), "{command}");
    }
    assert!(ScreenRules::none().for_command("claude").is_none());
}

#[test]
fn files_add_agents_and_replace_bundled_rules() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    write("claude.toml", "id = 'claude'");
    write("mine.toml", "id = 'mine'\naliases = ['mi']\n[[rules]]\nid = 'r'\nstate = 'idle'\ncontains = ['ok']");
    write("broken.toml", "id = ");
    write("notes.md", "not rules");
    std::fs::create_dir(dir.path().join("sub.toml")).unwrap();

    let (rules, errors) = ScreenRules::load(dir.path());
    let screen = Screen { text: "ok", title: "✳ Claude Code" };
    let of = |command: &str| rules.for_command(command).unwrap().verdict(screen);
    assert_eq!(of("claude"), Verdict::NoMatch, "a file without rules turns them off");
    assert_eq!(of("claude-code"), ScreenRules::bundled().for_command("claude").unwrap().verdict(screen), "only the names it lists");
    assert_eq!(named(of("mi")), ("idle", "r".to_owned()));
    let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].contains("broken.toml") && errors[0].contains("not a rule file"), "{errors:?}");
    assert!(errors[1].contains("cannot read") && errors[1].contains("sub.toml"), "{errors:?}");
}

#[test]
fn a_missing_directory_leaves_the_bundled_rules() {
    let dir = tempfile::tempdir().unwrap();
    let (rules, errors) = ScreenRules::load(&dir.path().join("none"));
    assert!(errors.is_empty(), "{errors:?}");
    assert!(rules.for_command("claude").is_some());

    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    let (rules, errors) = ScreenRules::load(&file);
    assert!(matches!(errors.as_slice(), [RulesError::Read { .. }]), "{errors:?}");
    assert!(rules.for_command("codex").is_some());
}

// What an agent draws changes with its version, so its rules are not frozen here beyond what
// auto-approve and the analyzer rely on.

fn claude(text: &str, title: &str) -> &'static str {
    named(ScreenRules::bundled().for_command("claude").unwrap().verdict(Screen { text, title })).0
}

const CLAUDE_PROMPT: &str = "● Done.\n\n────────────────\n❯ \n────────────────\n  ? for shortcuts";

#[test]
fn claude_working_idle_and_covered() {
    assert_eq!(claude(CLAUDE_PROMPT, "✳ Claude Code"), "idle");
    assert_eq!(claude(CLAUDE_PROMPT, "⠂ Claude Code"), "working");
    let spinner = format!("✻ Cooking… (12s · ↓ 1.2k tokens)\n\n{CLAUDE_PROMPT}");
    assert_eq!(claude(&spinner, ""), "working");
    assert_eq!(claude("old text\n  Showing detailed transcript · ctrl+o to toggle", ""), "covered");
}

#[test]
fn claude_permission_prompts_are_blocked() {
    for (question, detail) in [
        ("Do you want to proceed?", "Bash command\n\n  cargo test"),
        ("Do you want to make this edit to main.rs?", "Edit file"),
        ("Do you want to create notes.md?", "Create file"),
    ] {
        let screen = format!(
            "────────────────\n {detail}\n\n {question}\n ❯ 1. Yes\n   2. Yes, and don't ask again\n   3. No\n\n Esc to cancel · Tab to amend"
        );
        assert_eq!(claude(&screen, "✳ Claude Code"), "blocked", "{question}");
    }
}
