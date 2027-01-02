use anyhow::Result;
use coven_cli::harness::*;
use coven_runtime_spec::{Capabilities, ModelIdTransform, StreamArgs};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Hermetic command construction against an injected spec set — bypass
/// off, identity program resolution — so tests never read process env
/// (COVEN_HARNESS_ADAPTER_*, COVEN_CLAUDE_BYPASS_*, PATH/engine state).
fn command_parts_in_specs(
    specs: &[HarnessCommandSpec],
    harness_id: &str,
    prompt: &str,
    mode: HarnessLaunchMode,
    hint: Option<&ConversationHint>,
    familiar: Option<&FamiliarContext>,
    options: HarnessLaunchOptions<'_>,
) -> Result<(String, Vec<String>)> {
    command_parts_with_specs(
        specs,
        harness_id,
        prompt,
        mode,
        hint,
        familiar,
        options,
        false,
        false,
        |executable| executable.to_string(),
    )
}

/// [`command_parts_in_specs`] against the built-in spec set.
fn command_parts_with_built_ins(
    harness_id: &str,
    prompt: &str,
    mode: HarnessLaunchMode,
    hint: Option<&ConversationHint>,
    familiar: Option<&FamiliarContext>,
    options: HarnessLaunchOptions<'_>,
) -> Result<(String, Vec<String>)> {
    command_parts_in_specs(
        &built_in_harness_specs(),
        harness_id,
        prompt,
        mode,
        hint,
        familiar,
        options,
    )
}

#[test]
fn executable_exists_in_paths_finds_matching_file() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let executable_name = if cfg!(windows) { "codex.exe" } else { "codex" };
    let executable = temp_dir.path().join(executable_name);
    fs::write(&executable, "")?;
    make_executable(&executable)?;

    assert!(executable_exists_in_paths(
        "codex",
        vec![temp_dir.path().to_path_buf()]
    ));
    Ok(())
}

#[test]
fn executable_exists_in_paths_returns_false_when_missing() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    assert!(!executable_exists_in_paths(
        "claude",
        vec![temp_dir.path().to_path_buf()]
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn executable_exists_in_paths_rejects_non_executable_file() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    fs::write(temp_dir.path().join("codex"), "")?;

    assert!(!executable_exists_in_paths(
        "codex",
        vec![temp_dir.path().to_path_buf()]
    ));
    Ok(())
}

#[test]
fn executable_exists_in_paths_rejects_paths() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let executable = temp_dir.path().join("codex");
    fs::write(&executable, "")?;
    make_executable(&executable)?;

    assert!(!executable_exists_in_paths(
        temp_dir.path().join("codex").to_string_lossy().as_ref(),
        vec![temp_dir.path().to_path_buf()]
    ));
    Ok(())
}

#[test]
fn windows_spawn_resolution_prefers_cmd_shim_over_extensionless_npm_shim() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    fs::write(temp_dir.path().join("codex"), "#!/bin/sh\n")?;
    fs::write(temp_dir.path().join("codex.cmd"), "@echo off\r\n")?;

    let resolved = resolve_executable_in_paths_for_windows(
        "codex",
        vec![temp_dir.path().to_path_buf()],
        vec![".cmd".to_string(), ".exe".to_string()],
    )
    .expect("codex.cmd should be selected");

    assert_eq!(resolved, temp_dir.path().join("codex.cmd"));
    Ok(())
}

#[test]
fn windows_spawn_resolution_honors_pathext_across_path_directories() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let npm_bin = temp_dir.path().join("npm");
    let app_bin = temp_dir.path().join("app");
    fs::create_dir_all(&npm_bin)?;
    fs::create_dir_all(&app_bin)?;
    fs::write(npm_bin.join("codex.cmd"), "@echo off\r\n")?;
    // Match the simulated PATHEXT spelling exactly so the Windows
    // algorithm can be tested on a case-sensitive Unix filesystem.
    fs::write(app_bin.join("codex.EXE"), b"")?;

    let resolved = resolve_executable_in_paths_for_windows(
        "codex",
        vec![npm_bin, app_bin.clone()],
        vec![".EXE".to_string(), ".CMD".to_string()],
    )
    .expect("codex.exe should win PATHEXT precedence");

    assert_eq!(
        resolved.to_string_lossy().to_ascii_lowercase(),
        app_bin
            .join("codex.exe")
            .to_string_lossy()
            .to_ascii_lowercase()
    );
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_launch_argv_escaping_is_scoped_to_batch_modes_that_retain_the_shim() {
    let external_dir = r#"C:\Research & Evidence\資料 ^ 100%!"#;
    let native = sanitize_argv_for_program(
        "codex",
        HarnessLaunchMode::Interactive,
        r"C:\Tools\codex.exe",
        vec![external_dir.to_string()],
    );
    assert_eq!(native, [external_dir]);
    let noninteractive_batch = sanitize_argv_for_program(
        "codex",
        HarnessLaunchMode::NonInteractive,
        r"C:\Tools\codex.cmd",
        vec![external_dir.to_string()],
    );
    assert_eq!(noninteractive_batch, [external_dir]);
    let interactive_batch = sanitize_argv_for_program(
        "codex",
        HarnessLaunchMode::Interactive,
        r"C:\Tools\codex.cmd",
        vec![external_dir.to_string()],
    );
    assert_eq!(
        interactive_batch,
        [escape_cmd_shim_metacharacters(external_dir)]
    );
}

#[test]
fn built_in_harnesses_list_bundled_adapters_in_order() {
    let harnesses = built_in_harnesses();

    assert_eq!(harnesses.len(), 4);
    assert_eq!(harnesses[0].id, "codex");
    assert_eq!(harnesses[0].label, "Codex");
    assert_eq!(harnesses[0].executable, "codex");
    assert_eq!(harnesses[1].id, "claude");
    assert_eq!(harnesses[1].label, "Claude Code");
    assert_eq!(harnesses[1].executable, "claude");
    assert_eq!(harnesses[2].id, "coven-code");
    assert_eq!(harnesses[2].label, "Coven Code");
    assert_eq!(harnesses[2].executable, "coven-code");
    assert_eq!(harnesses[3].id, "copilot");
    assert_eq!(harnesses[3].label, "Copilot CLI");
    assert_eq!(harnesses[3].executable, "copilot");
}

#[test]
fn built_in_harnesses_include_first_run_recovery_commands() {
    let harnesses = built_in_harnesses();
    let codex = harnesses
        .iter()
        .find(|harness| harness.id == "codex")
        .expect("codex harness should exist");
    let claude = harnesses
        .iter()
        .find(|harness| harness.id == "claude")
        .expect("claude harness should exist");
    let copilot = harnesses
        .iter()
        .find(|harness| harness.id == "copilot")
        .expect("copilot harness should exist");

    assert!(codex.install_hint.contains("npm install -g @openai/codex"));
    assert!(codex.install_hint.contains("brew install --cask codex"));
    assert!(codex.install_hint.contains("codex"));
    assert!(codex.install_hint.contains("PATH"));

    assert!(claude
        .install_hint
        .contains("npm install -g @anthropic-ai/claude-code"));
    assert!(claude.install_hint.contains("claude auth login"));
    assert!(!claude.install_hint.contains("claude doctor"));
    assert!(claude.install_hint.contains("claude"));
    assert!(claude.install_hint.contains("PATH"));

    assert!(copilot
        .install_hint
        .contains("npm install -g @github/copilot"));
    assert!(copilot
        .install_hint
        .contains("brew install --cask copilot-cli"));
    assert!(copilot.install_hint.contains("copilot login"));
    assert!(copilot.install_hint.contains("PATH"));
}

#[test]
fn command_parts_for_known_harnesses_append_interactive_prompt() -> anyhow::Result<()> {
    assert_eq!(
        command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::Interactive)?,
        (
            "codex".to_string(),
            vec!["--".to_string(), "fix tests".to_string()]
        )
    );
    assert_eq!(
        command_parts_for_harness("claude", "polish ui", HarnessLaunchMode::Interactive)?,
        (
            "claude".to_string(),
            vec!["--".to_string(), "polish ui".to_string()]
        )
    );
    Ok(())
}

#[test]
fn command_parts_for_known_harnesses_use_noninteractive_entrypoints() -> anyhow::Result<()> {
    assert_eq!(
        command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?,
        (
            "codex".to_string(),
            vec![
                "exec".to_string(),
                "--skip-git-repo-check".to_string(),
                "--color".to_string(),
                "never".to_string(),
                "--".to_string(),
                "fix tests".to_string(),
            ]
        )
    );
    assert_eq!(
        command_parts_for_harness("claude", "polish ui", HarnessLaunchMode::NonInteractive)?,
        (
            "claude".to_string(),
            vec![
                "--print".to_string(),
                "--".to_string(),
                "polish ui".to_string()
            ]
        )
    );
    Ok(())
}

#[test]
fn dash_prefixed_prompts_stay_positional_behind_double_dash() -> anyhow::Result<()> {
    // A prompt starting with `-` must never parse as harness flags.
    for mode in [
        HarnessLaunchMode::Interactive,
        HarnessLaunchMode::NonInteractive,
    ] {
        for harness in ["codex", "claude"] {
            let (_, args) = command_parts_for_harness(harness, "--version; rm -rf /", mode)?;
            let separator = args
                .iter()
                .position(|a| a == "--")
                .expect("args must contain the options terminator");
            assert_eq!(args[separator + 1], "--version; rm -rf /");
            assert_eq!(
                args.len(),
                separator + 2,
                "prompt must be the final argv entry"
            );
        }
    }
    Ok(())
}

#[test]
fn command_spec_supports_prefix_args_for_future_harnesses() {
    let spec = HarnessCommandSpec {
        id: "future".to_string(),
        label: "Future Harness".to_string(),
        executable: "future".to_string(),
        prompt_flag: None,
        interactive_prompt_flag: None,
        interactive_prompt_prefix_args: vec!["chat".to_string()],
        non_interactive_prompt_prefix_args: vec!["exec".to_string(), "-q".to_string()],
        install_hint: "Install the future harness.".to_string(),
        source: "manifest".to_string(),
        manifest_path: None,
        system_prompt_flag: None,
        model_flag: None,
        model_arg_template: None,
        model_id_transform: ModelIdTransform::StripProvider,
        sandbox: None,
        add_dir_flag: None,
        capabilities: Capabilities::BASELINE,
        stream_args: None,
        stream_protocol: StreamProtocol::default(),
        effort_flag: None,
        models_command: None,
        continuity_args: None,
    };

    assert_eq!(
        spec.prompt_args("hello", HarnessLaunchMode::Interactive),
        vec!["chat".to_string(), "--".to_string(), "hello".to_string()]
    );
    assert_eq!(
        spec.prompt_args("hello", HarnessLaunchMode::NonInteractive),
        vec![
            "exec".to_string(),
            "-q".to_string(),
            "--".to_string(),
            "hello".to_string()
        ]
    );
}

#[test]
fn command_parts_reject_unknown_harnesses() {
    assert!(
        command_parts_for_harness("shell", "hello", HarnessLaunchMode::Interactive)
            .unwrap_err()
            .to_string()
            .contains("unsupported harness")
    );
    assert!(
        command_parts_for_harness("hermes", "hello", HarnessLaunchMode::Interactive)
            .unwrap_err()
            .to_string()
            .contains("unsupported harness")
    );
}

#[test]
fn unsupported_harness_message_points_to_external_adapter_manifest() {
    let message = unsupported_harness_message("hermes", &["codex", "claude"]);

    assert!(message.contains("unsupported harness `hermes`"));
    assert!(message.contains("Configured harnesses: codex, claude"));
    assert!(message.contains(EXTERNAL_ADAPTER_MANIFEST_ENV));
    assert!(message.contains(EXTERNAL_ADAPTER_DIRS_ENV));
    assert!(message.contains("coven adapter doctor hermes"));
}

#[test]
fn unsupported_grok_message_points_to_trusted_recipe() {
    let message = unsupported_harness_message("grok", &["codex", "claude"]);

    assert!(message.contains("coven adapter install grok"));
    assert!(message.contains("coven adapter doctor grok"));
}

#[test]
fn unsupported_opencode_message_points_to_trusted_recipe() {
    let message = unsupported_harness_message("opencode", &["codex", "claude"]);

    assert!(message.contains("coven adapter install opencode"));
    assert!(message.contains("coven adapter doctor opencode"));
}

#[test]
fn unsupported_message_for_an_unknown_harness_lists_every_recipe() {
    let message = unsupported_harness_message("not-a-real-harness", &["codex"]);

    assert!(message.contains("Known installable adapter recipes: agy, grok, hermes, opencode."));
}

#[test]
fn trusted_recipe_bytes_match_coven_runtimes_commit_7c093e5() {
    use sha2::{Digest, Sha256};

    for (id, expected_sha256) in [
        (
            "grok",
            "411d9d970bca7257e17481ba5ae04ef714fd85d031b6e2ee1c4bf843d1f6eb76",
        ),
        (
            "hermes",
            "85421471710e0a736d72f370c69361951731f2d63e255f271724a510bba5d8ef",
        ),
        (
            "opencode",
            "7d28d65e9776962c710da234c4e5c1fb9a4faee67467b02e0cbfe0e487c7520b",
        ),
    ] {
        let manifest = known_adapter_manifest(id).expect("known recipe");
        let actual_sha256 = Sha256::digest(manifest.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(actual_sha256, expected_sha256, "{id}");
    }
}

#[test]
fn cave_hermes_1_0_2_recipe_bytes_match_pr_465() {
    use sha2::{Digest, Sha256};

    for (platform, manifest, expected_sha256) in [
        (
            "posix",
            CAVE_HERMES_POSIX_1_0_2_MANIFEST,
            "d0ecc06979bb868e6ebf742a8babafbc2f39a759d369876096f919c4060ed7f1",
        ),
        (
            "windows",
            CAVE_HERMES_WINDOWS_1_0_2_MANIFEST,
            "1c0e97645a7fdb08e8d0c5ebc7994efa2de784f6ef818a55264cffe9e5723534",
        ),
    ] {
        let actual_sha256 = Sha256::digest(manifest.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(actual_sha256, expected_sha256, "{platform}");
    }
}

#[test]
fn trusted_recipe_size_candidates_cover_current_and_legacy_manifests() {
    for id in ["agy", "grok", "hermes", "opencode"] {
        let current = known_adapter_manifest(id).expect("current recipe");
        assert!(
            trusted_adapter_manifest_size_is_candidate(id, current.len() as u64),
            "{id} current"
        );

        for legacy in legacy_adapter_manifests(id) {
            assert!(
                trusted_adapter_manifest_size_is_candidate(id, legacy.len() as u64),
                "{id} legacy"
            );
        }

        let oversized = std::iter::once(current)
            .chain(legacy_adapter_manifests(id).iter().copied())
            .map(str::len)
            .max()
            .expect("at least the current recipe") as u64
            + 1;
        assert!(
            !trusted_adapter_manifest_size_is_candidate(id, oversized),
            "{id} oversized"
        );
    }

    assert!(!trusted_adapter_manifest_size_is_candidate(
        "unknown",
        HERMES_ADAPTER_MANIFEST.len() as u64
    ));
}

#[test]
fn exact_legacy_trusted_recipes_load_current_recipe_in_memory() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(trusted_adapter_dir(&coven_home))?;

    for (id, legacy) in [
        ("grok", LEGACY_GROK_BUILD_ADAPTER_MANIFEST),
        ("hermes", LEGACY_HERMES_ADAPTER_MANIFEST),
        ("opencode", LEGACY_OPENCODE_ADAPTER_MANIFEST),
    ] {
        fs::write(trusted_adapter_manifest_path(&coven_home, id), legacy)?;
    }

    let sources = trusted_adapter_manifest_sources(&coven_home);
    assert_eq!(sources.len(), 3);
    for source in sources {
        let id = source
            .path()
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("adapter id");
        assert!(trusted_adapter_manifest_matches_recipe(source.path(), id));
        match &source {
            AdapterManifestSource::TrustedRecipe { manifest, .. } => {
                assert_eq!(
                    *manifest,
                    known_adapter_manifest(id).expect("current recipe")
                );
            }
            AdapterManifestSource::Path(_) => panic!("legacy trusted source must migrate"),
        }
        let specs = source.load_specs(&built_in_harness_specs())?;
        let spec = specs
            .iter()
            .find(|spec| spec.id == id)
            .expect("migrated adapter");
        if id == "hermes" {
            assert_eq!(spec.executable, "hermes");
            assert_eq!(spec.prompt_flag.as_deref(), Some("--query"));
        }
        if matches!(id, "hermes" | "opencode") {
            assert_eq!(spec.model_id_transform, ModelIdTransform::Preserve);
        }
    }
    Ok(())
}

#[test]
fn cave_hermes_1_0_2_recipes_load_current_recipe_in_memory() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(trusted_adapter_dir(&coven_home))?;
    let path = trusted_adapter_manifest_path(&coven_home, "hermes");

    for (platform, legacy) in [
        ("posix", CAVE_HERMES_POSIX_1_0_2_MANIFEST),
        ("windows", CAVE_HERMES_WINDOWS_1_0_2_MANIFEST),
    ] {
        fs::write(&path, legacy)?;
        assert!(
            trusted_adapter_manifest_matches_recipe(&path, "hermes"),
            "{platform} Cave 1.0.2 recipe"
        );

        let mut sources = trusted_adapter_manifest_sources(&coven_home);
        assert_eq!(sources.len(), 1, "{platform}");
        let specs = sources.remove(0).load_specs(&built_in_harness_specs())?;
        let hermes = specs
            .iter()
            .find(|spec| spec.id == "hermes")
            .expect("current Hermes recipe");
        assert_eq!(hermes.executable, "hermes", "{platform}");
        assert_eq!(hermes.prompt_flag.as_deref(), Some("--query"), "{platform}");
        assert_eq!(
            hermes.model_id_transform,
            ModelIdTransform::Preserve,
            "{platform}"
        );

        let mut modified = legacy.to_string();
        modified.replace_range(0..1, "[");
        assert_eq!(modified.len(), legacy.len(), "{platform}");
        fs::write(&path, modified)?;
        assert!(
            !trusted_adapter_manifest_matches_recipe(&path, "hermes"),
            "{platform} same-length mutation"
        );
    }
    Ok(())
}

#[test]
fn modified_legacy_recipe_bytes_are_not_trusted() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    for (id, legacy) in [
        ("grok", LEGACY_GROK_BUILD_ADAPTER_MANIFEST),
        ("hermes", LEGACY_HERMES_ADAPTER_MANIFEST),
        ("opencode", LEGACY_OPENCODE_ADAPTER_MANIFEST),
    ] {
        let path = temp_dir.path().join(format!("{id}.json"));
        let mut modified = legacy.to_string();
        modified.replace_range(0..1, "[");
        assert_eq!(modified.len(), legacy.len(), "{id}");
        fs::write(&path, modified)?;
        assert!(!trusted_adapter_manifest_matches_recipe(&path, id), "{id}");
    }
    Ok(())
}

#[test]
fn grok_recipe_matches_headless_cli_contract() -> anyhow::Result<()> {
    let specs = parse_external_harness_specs(
        GROK_BUILD_ADAPTER_MANIFEST,
        Path::new("grok.json"),
        &built_in_harness_specs(),
    )?;
    let grok = specs
        .iter()
        .find(|spec| spec.id == "grok")
        .expect("Grok Build recipe should parse");

    assert_eq!(grok.label, "Grok Build");
    assert_eq!(grok.executable, "grok");
    assert_eq!(grok.prompt_flag.as_deref(), Some("--single"));
    assert_eq!(grok.interactive_prompt_flag.as_deref(), Some("--single"));
    assert_eq!(grok.system_prompt_flag.as_deref(), Some("--rules"));
    assert_eq!(
        grok.model_args("xai/grok-build")?,
        ["--model", "grok-build"]
    );
    assert_eq!(
        grok.prompt_args("fix tests", HarnessLaunchMode::NonInteractive),
        [
            "--no-auto-update",
            "--no-alt-screen",
            "--output-format",
            "plain",
            "--single=fix tests",
        ]
    );
    assert_eq!(
        grok.sandbox_args(Permission::Full),
        ["--permission-mode", "bypassPermissions", "--sandbox", "off",]
    );
    assert_eq!(
        grok.sandbox_args(Permission::ReadOnly),
        ["--permission-mode", "default", "--sandbox", "read-only"]
    );
    assert!(grok.capabilities.preassigned_session_id);
    assert!(!grok.capabilities.stream);

    let session_id = "11111111-2222-4333-8444-555555555555";
    assert_eq!(
        continuity_args(
            grok,
            HarnessLaunchMode::NonInteractive,
            &ConversationHint::Init {
                id: session_id.to_string(),
            },
        ),
        Some(vec![
            "--no-auto-update".to_string(),
            "--no-alt-screen".to_string(),
            "--output-format".to_string(),
            "plain".to_string(),
            "--session-id".to_string(),
            session_id.to_string(),
        ])
    );
    assert_eq!(
        continuity_args(
            grok,
            HarnessLaunchMode::NonInteractive,
            &ConversationHint::Resume {
                id: session_id.to_string(),
            },
        ),
        Some(vec![
            "--no-auto-update".to_string(),
            "--no-alt-screen".to_string(),
            "--output-format".to_string(),
            "plain".to_string(),
            "--resume".to_string(),
            session_id.to_string(),
        ])
    );
    Ok(())
}

#[test]
fn installed_grok_recipe_constructs_complete_launch_argv() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = trusted_adapter_dir(&coven_home);
    fs::create_dir_all(&adapter_dir)?;
    fs::write(
        trusted_adapter_manifest_path(&coven_home, "grok"),
        GROK_BUILD_ADAPTER_MANIFEST,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        coven_home: Some(coven_home),
        ..Default::default()
    })?;
    let familiar = FamiliarContext {
        id: "charm".to_string(),
        display_name: "Charm".to_string(),
        role: None,
    };
    let conversation = ConversationHint::Init {
        id: "11111111-2222-4333-8444-555555555555".to_string(),
    };

    let parts = command_parts_in_specs(
        &specs,
        "grok",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        Some(&conversation),
        Some(&familiar),
        HarnessLaunchOptions {
            model: Some("xai/grok-build"),
            permission: Some(Permission::ReadOnly),
            ..Default::default()
        },
    )?;

    assert_eq!(
        parts,
        (
            "grok".to_string(),
            vec![
                "--model".to_string(),
                "grok-build".to_string(),
                "--permission-mode".to_string(),
                "default".to_string(),
                "--sandbox".to_string(),
                "read-only".to_string(),
                "--rules".to_string(),
                familiar.identity_preamble(),
                "--no-auto-update".to_string(),
                "--no-alt-screen".to_string(),
                "--output-format".to_string(),
                "plain".to_string(),
                "--session-id".to_string(),
                conversation.id().to_string(),
                "--single=fix tests".to_string(),
            ],
        )
    );
    Ok(())
}

/// A `--permission`-omitted launch must not silently invent a sandbox
/// flag for grok: per the recipe's own doc comment, Grok's headless
/// default has not been verified as non-blocking, so this documents
/// today's actual behavior (no sandbox/permission-mode flag at all)
/// rather than assume it's safe.
#[test]
fn installed_grok_recipe_omits_sandbox_flags_when_permission_is_unset() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = trusted_adapter_dir(&coven_home);
    fs::create_dir_all(&adapter_dir)?;
    fs::write(
        trusted_adapter_manifest_path(&coven_home, "grok"),
        GROK_BUILD_ADAPTER_MANIFEST,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        coven_home: Some(coven_home),
        ..Default::default()
    })?;

    let (_, args) = command_parts_in_specs(
        &specs,
        "grok",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions::default(),
    )?;

    assert!(!args.contains(&"--permission-mode".to_string()));
    assert!(!args.contains(&"--sandbox".to_string()));
    Ok(())
}

/// The session settings `coven run agy --permission read-only` passes.
/// Kept as one constant so the argv tests and the JSON-shape test agree.
const AGY_READ_ONLY_SETTINGS_ARG: &str =
    r#"--settings={"permissions":{"deny":["write_file(*)","command(*)"]}}"#;

fn agy_recipe_spec() -> anyhow::Result<HarnessCommandSpec> {
    let specs = parse_external_harness_specs(
        AGY_ADAPTER_MANIFEST,
        Path::new("agy.json"),
        &built_in_harness_specs(),
    )?;
    Ok(specs
        .into_iter()
        .find(|spec| spec.id == "agy")
        .expect("Antigravity CLI recipe should parse"))
}

fn installed_agy_specs() -> anyhow::Result<(tempfile::TempDir, Vec<HarnessCommandSpec>)> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(trusted_adapter_dir(&coven_home))?;
    fs::write(
        trusted_adapter_manifest_path(&coven_home, "agy"),
        known_adapter_manifest("agy").expect("agy is an installable recipe"),
    )?;
    let specs = configured_harness_specs_from(&AdapterEnv {
        coven_home: Some(coven_home),
        ..Default::default()
    })?;
    Ok((temp_dir, specs))
}

/// Cave's 0.1.0 registry manifest remains trusted through
/// `legacy_adapter_manifests` so existing `COVEN_HOME/adapters/agy.json` files
/// keep working without `COVEN_HARNESS_ADAPTER_DIRS` while executing the
/// updated in-memory recipe.
#[test]
fn agy_recipe_bytes_match_the_manifest_cave_writes_from_the_registry() -> anyhow::Result<()> {
    let cave = include_str!("../tests/fixtures/agy/cave-registry-manifest.json");
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("agy.json");
    fs::write(&path, cave)?;
    assert!(trusted_adapter_manifest_matches_recipe(&path, "agy"));
    Ok(())
}

#[test]
fn agy_is_an_installable_recipe_and_not_a_bundled_default() {
    assert_eq!(known_adapter_manifest("agy"), Some(AGY_ADAPTER_MANIFEST));
    assert!(known_adapter_recipe_names().contains(&"agy"));
    assert!(
        built_in_harness_specs().iter().all(|spec| spec.id != "agy"),
        "agy must stay an opt-in recipe"
    );
}

#[test]
fn unsupported_agy_message_points_to_trusted_recipe() {
    let message = unsupported_harness_message("agy", &["codex", "claude"]);

    assert!(message.contains("coven adapter install agy"));
    assert!(message.contains("coven adapter doctor agy"));
}

#[test]
fn agy_recipe_matches_headless_cli_contract() -> anyhow::Result<()> {
    let agy = agy_recipe_spec()?;

    assert_eq!(agy.label, "Antigravity CLI");
    assert_eq!(agy.executable, "agy");
    assert_eq!(agy.prompt_flag.as_deref(), Some("--print"));
    assert_eq!(
        agy.interactive_prompt_flag.as_deref(),
        Some("--prompt-interactive")
    );
    // agy has no system-prompt flag: identity rides in the prompt.
    assert_eq!(agy.system_prompt_flag, None);
    assert_eq!(
        agy.model_args("google/gemini-4-neon")?,
        ["--model", "gemini-4-neon"]
    );
    assert_eq!(
        agy.prompt_args("fix tests", HarnessLaunchMode::NonInteractive),
        [
            "--output-format",
            "text",
            "--disable-slash-commands",
            "--print=fix tests"
        ]
    );
    assert_eq!(
        agy.prompt_args("fix tests", HarnessLaunchMode::Interactive),
        ["--prompt-interactive=fix tests"]
    );
    assert_eq!(
        agy.add_dir_args(&["/tmp/a".to_string(), "/tmp/b".to_string()]),
        ["--add-dir", "/tmp/a", "--add-dir", "/tmp/b"]
    );
    assert_eq!(
        agy.sandbox_args(Permission::Full),
        ["--mode", "accept-edits"]
    );
    assert_eq!(
        agy.sandbox_args(Permission::ReadOnly),
        [AGY_READ_ONLY_SETTINGS_ARG]
    );
    assert!(!agy.capabilities.preassigned_session_id);
    Ok(())
}

/// agy rejects a stray positional argument, so a prompt can only travel
/// as the value of `--print`. The `=` form keeps a prompt that looks like
/// a flag from being parsed as one.
#[test]
fn agy_prompt_that_looks_like_a_flag_stays_the_prompt() -> anyhow::Result<()> {
    let agy = agy_recipe_spec()?;

    for prompt in ["-x", "--dangerously-skip-permissions", "--print=other"] {
        let args = agy.prompt_args(prompt, HarnessLaunchMode::NonInteractive);
        assert_eq!(args.last(), Some(&format!("--print={prompt}")), "{prompt}");
        assert_eq!(args.len(), 4, "{prompt}");
    }
    Ok(())
}

/// The read-only mapping is one argv entry holding a JSON object. Pin the
/// object's meaning, not only its bytes, so an edit that leaves valid
/// JSON but drops a deny rule fails here.
#[test]
fn agy_read_only_settings_deny_writes_and_commands() -> anyhow::Result<()> {
    let agy = agy_recipe_spec()?;
    let args = agy.sandbox_args(Permission::ReadOnly);
    assert_eq!(args.len(), 1);
    let json = args[0]
        .strip_prefix("--settings=")
        .expect("read-only must bind session settings with `=`");
    let settings: serde_json::Value = serde_json::from_str(json)?;

    assert_eq!(
        settings,
        serde_json::json!({
            "permissions": { "deny": ["write_file(*)", "command(*)"] }
        })
    );
    Ok(())
}

/// agy cannot be handed a session id up front, and resuming needs an id
/// only its own output reveals. Until Coven reads that id, every turn is
/// a fresh conversation and no continuity flag may be invented.
#[test]
fn agy_recipe_declares_stream_effort_and_model_listing() -> anyhow::Result<()> {
    let agy = agy_recipe_spec()?;

    assert!(agy.capabilities.stream);
    assert!(agy.capabilities.think);
    assert!(agy.capabilities.speed);
    assert_eq!(agy.stream_protocol, StreamProtocol::AgyStreamJson);
    assert_eq!(
        agy.stream_args,
        Some(StreamArgs {
            prefix_args: vec![
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--input-format".to_string(),
                "stream-json".to_string(),
                "--disable-slash-commands".to_string(),
            ],
            session_id_flag: None,
            resume_flag: Some("--conversation".to_string()),
        })
    );
    assert_eq!(agy.effort_flag.as_deref(), Some("--effort"));
    assert_eq!(agy.models_command, Some(vec!["models".to_string()]));
    Ok(())
}

#[test]
fn agy_edit_policy_only_permits_streamed_edits() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;
    let build = |mode| {
        command_parts_in_specs(
            &specs,
            "agy",
            "not argv",
            mode,
            None,
            None,
            HarnessLaunchOptions {
                launch_policy: Some(&LaunchPolicy::AntigravityEditTurn),
                ..Default::default()
            },
        )
    };
    let (_, args) = build(HarnessLaunchMode::Stream)?;
    assert_eq!(
        args,
        [
            "--mode",
            "accept-edits",
            r#"--settings={"permissions":{"deny":["command(*)"]}}"#,
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--disable-slash-commands"
        ]
    );
    assert!(build(HarnessLaunchMode::NonInteractive).is_err());
    Ok(())
}

#[test]
fn agy_chat_applies_the_enforced_read_only_recipe_to_streams() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;
    let policy = LaunchPolicy::EnforcedPermission(Permission::ReadOnly);
    let (_, args) = command_parts_in_specs(
        &specs,
        "agy",
        "never an argv",
        HarnessLaunchMode::Stream,
        None,
        None,
        HarnessLaunchOptions {
            launch_policy: Some(&policy),
            ..Default::default()
        },
    )?;
    assert_eq!(
        args,
        [
            AGY_READ_ONLY_SETTINGS_ARG,
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--disable-slash-commands"
        ]
    );
    Ok(())
}

/// A stream session takes its prompts on stdin, so the launch carries no
/// prompt argument: `agy` drops a `--print` prompt in that mode.
#[test]
fn installed_agy_recipe_launches_a_stream_session_without_a_prompt_argument() -> anyhow::Result<()>
{
    let (_temp_dir, specs) = installed_agy_specs()?;

    let parts = command_parts_in_specs(
        &specs,
        "agy",
        "",
        HarnessLaunchMode::Stream,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("google/gemini-4-neon"),
            think: true,
            ..Default::default()
        },
    )?;

    assert_eq!(
        parts,
        (
            "agy".to_string(),
            vec![
                "--model".to_string(),
                "gemini-4-neon".to_string(),
                "--effort".to_string(),
                "high".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--input-format".to_string(),
                "stream-json".to_string(),
                "--disable-slash-commands".to_string(),
            ],
        )
    );
    assert_eq!(
        declared_stream_protocol_in(&specs, "agy"),
        StreamProtocol::AgyStreamJson
    );
    Ok(())
}

#[test]
fn installed_agy_recipe_maps_think_and_speed_to_effort() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;
    let effort = |options: HarnessLaunchOptions<'_>| -> anyhow::Result<Option<String>> {
        let (_, args) = command_parts_in_specs(
            &specs,
            "agy",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            options,
        )?;
        Ok(args
            .iter()
            .position(|arg| arg == "--effort")
            .map(|at| args[at + 1].clone()))
    };

    assert_eq!(effort(HarnessLaunchOptions::default())?, None);
    assert_eq!(
        effort(HarnessLaunchOptions {
            think: true,
            ..Default::default()
        })?
        .as_deref(),
        Some("high")
    );
    for (speed, level) in [
        (HarnessSpeed::Fast, "low"),
        (HarnessSpeed::Balanced, "medium"),
        (HarnessSpeed::Thorough, "high"),
    ] {
        assert_eq!(
            effort(HarnessLaunchOptions {
                speed: Some(speed),
                ..Default::default()
            })?
            .as_deref(),
            Some(level)
        );
    }
    Ok(())
}

fn effort_test_manifest(extra: &str) -> String {
    format!(
        r#"{{"adapters":[{{"id":"custom","label":"Custom","executable":"custom",
        "interactive_prompt_prefix_args":[],"non_interactive_prompt_prefix_args":[],
        "install_hint":"Install custom."{extra}}}]}}"#
    )
}

fn parse_custom(extra: &str) -> anyhow::Result<Vec<HarnessCommandSpec>> {
    parse_external_harness_specs(
        &effort_test_manifest(extra),
        Path::new("custom.json"),
        &built_in_harness_specs(),
    )
}

/// The effort flag is the adapter's declaration: no harness id is special.
#[test]
fn effort_flag_is_declared_by_the_adapter_not_by_its_id() -> anyhow::Result<()> {
    let mut specs = built_in_harness_specs();
    specs.extend(parse_custom(
        r#","capabilities":{"think":true},"effort_flag":"--reasoning-effort""#,
    )?);
    let (_, args) = command_parts_in_specs(
        &specs,
        "custom",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            think: true,
            ..Default::default()
        },
    )?;
    assert_eq!(args[..2], ["--reasoning-effort", "high"]);

    let mut legacy = built_in_harness_specs();
    legacy.extend(parse_custom(r#","capabilities":{"think":true}"#)?);
    let (_, args) = command_parts_in_specs(
        &legacy,
        "custom",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            think: true,
            ..Default::default()
        },
    )?;
    assert!(
        !args.iter().any(|arg| arg == "high"),
        "an adapter that declares no effort flag gets no effort argument"
    );
    Ok(())
}

#[test]
fn built_in_effort_flags_match_the_harnesses_that_take_one() {
    let specs = built_in_harness_specs();
    let flag = |id: &str| {
        specs
            .iter()
            .find(|spec| spec.id == id)
            .and_then(|spec| spec.effort_flag.clone())
    };
    assert_eq!(flag("claude").as_deref(), Some("--effort"));
    assert_eq!(flag("copilot").as_deref(), Some("--effort"));
    assert_eq!(
        flag(coven_cli::internal::ENGINE_HARNESS_ID).as_deref(),
        Some("--effort")
    );
    assert_eq!(flag("codex"), None);
}

#[test]
fn manifest_rejects_effort_stream_protocol_and_model_listing_that_cannot_work() {
    for (extra, expected) in [
        (r#","effort_flag":"--effort""#, "effort_flag"),
        (
            r#","capabilities":{"think":true},"effort_flag":"  ""#,
            "effort_flag",
        ),
        (r#","stream_protocol":"agy-stream-json""#, "stream_protocol"),
        (r#","models_command":[]"#, "models_command"),
        (r#","models_command":["models"," "]"#, "models_command"),
    ] {
        let Err(error) = parse_custom(extra) else {
            panic!("a manifest with {extra} must be rejected");
        };
        assert!(
            format!("{error:#}").contains(expected),
            "the refusal for {extra} must name `{expected}`: {error:#}"
        );
    }
}

#[test]
fn a_one_shot_stream_prompt_uses_the_declared_prompt_flag() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;
    assert_eq!(
        stream_prompt_args_in(&specs, "agy", "-x explain"),
        ["--print=-x explain"]
    );
    assert_eq!(
        stream_prompt_args_in(&specs, "claude", "-x explain"),
        ["--", "-x explain"]
    );
    assert_eq!(
        declared_stream_protocol_in(&specs, "claude"),
        StreamProtocol::ClaudeStreamJson
    );
    assert_eq!(
        declared_stream_protocol_in(&specs, "no-such-harness"),
        StreamProtocol::ClaudeStreamJson
    );
    Ok(())
}

#[test]
fn only_an_adapter_that_declares_a_model_listing_has_a_models_command() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;
    assert_eq!(
        models_command_in(&specs, "agy"),
        Some(("agy".to_string(), vec!["models".to_string()]))
    );
    assert_eq!(models_command_in(&specs, "claude"), None);
    assert_eq!(models_command_in(&specs, "no-such-harness"), None);
    Ok(())
}

/// The chat app resumes a conversation only when it can name it up front
/// or capture its id. `agy` offers neither outside the stream itself.
#[test]
fn agy_chat_sessions_do_not_claim_cross_launch_resume() -> anyhow::Result<()> {
    assert!(!spec_supports_chat_resume(&agy_recipe_spec()?));
    Ok(())
}

#[test]
fn agy_recipe_declares_conversation_resume_without_preassigned_session_id() -> anyhow::Result<()> {
    let agy = agy_recipe_spec()?;
    let id = "11111111-2222-4333-8444-555555555555".to_string();

    assert_eq!(
        agy.continuity_args,
        Some(ContinuityArgs {
            init_prefix_args: Vec::new(),
            resume_prefix_args: Vec::new(),
            session_id_flag: None,
            resume_flag: Some("--conversation".to_string()),
        })
    );
    assert_eq!(
        continuity_args(
            &agy,
            HarnessLaunchMode::NonInteractive,
            &ConversationHint::Init { id: id.clone() },
        ),
        None
    );
    assert_eq!(
        continuity_args(
            &agy,
            HarnessLaunchMode::NonInteractive,
            &ConversationHint::Resume { id: id.clone() },
        ),
        Some(vec!["--conversation".to_string(), id.clone()])
    );
    assert_eq!(
        stream_args(&agy, Some(&ConversationHint::Resume { id: id.clone() })),
        Some(vec![
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--disable-slash-commands".to_string(),
            "--conversation".to_string(),
            id,
        ])
    );
    Ok(())
}

#[test]
fn agy_omits_effort_for_orchestrator_and_effort_suffixed_models() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;
    for model in [
        "gemini-pro-orchestrator-neon",
        "gemini-pro-orchestrator",
        "google/gemini-pro-orchestrator-neon",
        "gemini-4-neon-xhigh",
        "gemini-4-neon-high",
        "gemini-4-carbon-medium",
        "gemini-4-hydrogen-low",
        "google/gemini-4-hydrogen-low",
    ] {
        let (_, args) = command_parts_in_specs(
            &specs,
            "agy",
            "hi",
            HarnessLaunchMode::Stream,
            None,
            None,
            HarnessLaunchOptions {
                model: Some(model),
                think: true,
                speed: Some(HarnessSpeed::Fast),
                ..Default::default()
            },
        )?;
        assert!(
            !args.iter().any(|arg| arg == "--effort"),
            "fixed-effort or orchestrator model `{model}` must not receive --effort: {args:?}"
        );
    }
    let (_, family_args) = command_parts_in_specs(
        &specs,
        "agy",
        "hi",
        HarnessLaunchMode::Stream,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("gemini-4-neon"),
            speed: Some(HarnessSpeed::Fast),
            ..Default::default()
        },
    )?;
    assert!(family_args.windows(2).any(|w| w == ["--effort", "low"]));
    Ok(())
}

#[test]
fn installed_agy_recipe_constructs_complete_launch_argv() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;
    let familiar = FamiliarContext {
        id: "charm".to_string(),
        display_name: "Charm".to_string(),
        role: None,
    };
    let add_dirs = ["/tmp/a".to_string(), "/tmp/b".to_string()];

    let parts = command_parts_in_specs(
        &specs,
        "agy",
        "-x fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        Some(&familiar),
        HarnessLaunchOptions {
            model: Some("google/gemini-4-carbon-high"),
            permission: Some(Permission::ReadOnly),
            add_dirs: &add_dirs,
            ..Default::default()
        },
    )?;

    assert_eq!(
        parts,
        (
            "agy".to_string(),
            vec![
                "--model".to_string(),
                "gemini-4-carbon-high".to_string(),
                AGY_READ_ONLY_SETTINGS_ARG.to_string(),
                "--add-dir".to_string(),
                "/tmp/a".to_string(),
                "--add-dir".to_string(),
                "/tmp/b".to_string(),
                "--output-format".to_string(),
                "text".to_string(),
                "--disable-slash-commands".to_string(),
                format!("--print={}\n\n-x fix tests", familiar.identity_preamble()),
            ],
        )
    );
    Ok(())
}

/// `full` is `--mode accept-edits`, the maintainer's choice recorded on
/// OpenCoven/coven-cave#6850. Against agy 1.5.27 it let file edits run in
/// the working directory and every `--add-dir`, and denied edits outside
/// them and every shell command. `--dangerously-skip-permissions` would
/// allow all of those, outside writes included.
#[test]
fn installed_agy_recipe_maps_full_permission_to_accept_edits() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;

    let (_, args) = command_parts_in_specs(
        &specs,
        "agy",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            permission: Some(Permission::Full),
            ..Default::default()
        },
    )?;

    assert_eq!(
        args,
        [
            "--mode",
            "accept-edits",
            "--output-format",
            "text",
            "--disable-slash-commands",
            "--print=fix tests"
        ]
    );
    Ok(())
}

/// With `--permission` omitted Coven adds no permission argument, so agy
/// runs in its own headless default. That default is not `full`; the docs
/// page says so. This pins that Coven invents nothing.
#[test]
fn installed_agy_recipe_adds_no_permission_args_when_permission_is_unset() -> anyhow::Result<()> {
    let (_temp_dir, specs) = installed_agy_specs()?;

    let (_, args) = command_parts_in_specs(
        &specs,
        "agy",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions::default(),
    )?;

    assert_eq!(
        args,
        [
            "--output-format",
            "text",
            "--disable-slash-commands",
            "--print=fix tests"
        ]
    );
    Ok(())
}

#[test]
fn opencode_recipe_matches_registry_contract() -> anyhow::Result<()> {
    let specs = parse_external_harness_specs(
        OPENCODE_ADAPTER_MANIFEST,
        Path::new("opencode.json"),
        &built_in_harness_specs(),
    )?;
    let opencode = specs
        .iter()
        .find(|spec| spec.id == "opencode")
        .expect("OpenCode recipe should parse");

    assert_eq!(opencode.label, "OpenCode");
    assert_eq!(opencode.executable, "opencode");
    // OpenCode keeps system prompts and tools in its own project config
    // (AGENTS.md / opencode.json); there is no flag surface for them.
    assert_eq!(opencode.prompt_flag, None);
    assert_eq!(opencode.system_prompt_flag, None);
    assert_eq!(
        opencode.model_args("anthropic/claude-sonnet-4-5")?,
        ["--model", "anthropic/claude-sonnet-4-5"]
    );
    // Non-interactive one-shots ride `opencode run` with the prompt as a
    // positional behind the options terminator.
    assert_eq!(
        opencode.prompt_args("fix tests", HarnessLaunchMode::NonInteractive),
        ["run", "--", "fix tests"]
    );
    assert!(!opencode.capabilities.stream);
    assert!(!opencode.capabilities.preassigned_session_id);
    assert!(!opencode.capabilities.think);
    assert!(!opencode.capabilities.speed);
    // No sandbox mapping declared: permission requests yield no argv.
    assert!(opencode.sandbox_args(Permission::Full).is_empty());
    assert!(opencode.sandbox_args(Permission::ReadOnly).is_empty());
    // No continuity args declared: conversation hints yield no argv, so
    // chat resume stays off for OpenCode.
    assert_eq!(
        continuity_args(
            opencode,
            HarnessLaunchMode::NonInteractive,
            &ConversationHint::Init {
                id: "11111111-2222-4333-8444-555555555555".to_string(),
            },
        ),
        None
    );
    assert_eq!(
        continuity_args(
            opencode,
            HarnessLaunchMode::NonInteractive,
            &ConversationHint::Resume {
                id: "11111111-2222-4333-8444-555555555555".to_string(),
            },
        ),
        None
    );
    Ok(())
}

#[test]
fn opencode_recipe_is_byte_identical_to_its_installed_form() {
    // `trusted_adapter_manifest_matches_recipe` trusts a
    // `$COVEN_HOME/adapters/opencode.json` only when it byte-equals the
    // embedded recipe, and the Cave installs the registry manifest
    // verbatim — so the recipe must parse cleanly and round-trip as-is.
    assert_eq!(
        known_adapter_manifest("opencode"),
        Some(OPENCODE_ADAPTER_MANIFEST)
    );
    assert!(OPENCODE_ADAPTER_MANIFEST.ends_with("}\n"));
}

#[test]
fn installed_opencode_recipe_constructs_complete_launch_argv() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = trusted_adapter_dir(&coven_home);
    fs::create_dir_all(&adapter_dir)?;
    fs::write(
        trusted_adapter_manifest_path(&coven_home, "opencode"),
        OPENCODE_ADAPTER_MANIFEST,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        coven_home: Some(coven_home),
        ..Default::default()
    })?;
    let familiar = FamiliarContext {
        id: "charm".to_string(),
        display_name: "Charm".to_string(),
        role: None,
    };

    let parts = command_parts_in_specs(
        &specs,
        "opencode",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        Some(&familiar),
        HarnessLaunchOptions {
            model: Some("anthropic/claude-sonnet-4-5"),
            permission: Some(Permission::ReadOnly),
            ..Default::default()
        },
    )?;

    // No system-prompt flag: identity prepends to the prompt. No sandbox
    // mapping: the permission request forwards no argv (the run layer
    // warns instead).
    assert_eq!(
        parts,
        (
            "opencode".to_string(),
            vec![
                "--model".to_string(),
                "anthropic/claude-sonnet-4-5".to_string(),
                "run".to_string(),
                "--".to_string(),
                format!(
                    "{preamble}\n\nfix tests",
                    preamble = familiar.identity_preamble()
                ),
            ],
        )
    );
    Ok(())
}

#[test]
fn chat_resume_support_is_driven_by_declared_continuity() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = trusted_adapter_dir(&coven_home);
    fs::create_dir_all(&adapter_dir)?;
    fs::write(
        trusted_adapter_manifest_path(&coven_home, "grok"),
        GROK_BUILD_ADAPTER_MANIFEST,
    )?;
    fs::write(
        trusted_adapter_manifest_path(&coven_home, "opencode"),
        OPENCODE_ADAPTER_MANIFEST,
    )?;

    let harnesses = configured_chat_harnesses_from(&AdapterEnv {
        coven_home: Some(coven_home),
        ..Default::default()
    })?;
    let supports_resume = |id: &str| {
        harnesses
            .iter()
            .find(|harness| harness.summary.id == id)
            .is_some_and(|harness| harness.supports_chat_resume)
    };

    // Built-ins: claude/copilot pre-assign ids, codex captures its id
    // from first-turn output.
    assert!(supports_resume("claude"));
    assert!(supports_resume("codex"));
    assert!(supports_resume("copilot"));
    // The engine declares continuity args for `coven run` flows, but its
    // `--session-id` is a tracking tag, not a persistence key, so chat
    // resume stays off (see the carve-out on the function).
    assert!(!supports_resume(coven_cli::internal::ENGINE_HARNESS_ID));
    // Installed adapters follow their declared continuity args.
    assert!(supports_resume("grok"));
    assert!(!supports_resume("opencode"));
    // Unknown / not-installed ids resolve to no spec, hence no resume.
    assert!(!supports_resume("hermes"));
    assert!(!supports_resume("not-a-real-harness"));
    Ok(())
}

#[test]
fn external_manifest_can_register_hermes_without_making_it_built_in() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("adapters.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "hermes",
              "label": "Hermes Agent",
              "executable": "hermes",
              "interactive_prompt_prefix_args": ["chat", "--source", "coven", "-q"],
              "non_interactive_prompt_prefix_args": ["chat", "--source", "coven", "-Q", "-q"],
              "install_hint": "Install Hermes Agent and configure it before using this adapter.",
              "system_prompt_flag": null
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        manifest_path: Some(manifest.into()),
        ..Default::default()
    })?;
    let parts = command_parts_in_specs(
        &specs,
        "hermes",
        "audit repo",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions::default(),
    );

    assert_eq!(
        parts?,
        (
            "hermes".to_string(),
            vec![
                "chat".to_string(),
                "--source".to_string(),
                "coven".to_string(),
                "-Q".to_string(),
                "-q".to_string(),
                "--".to_string(),
                "audit repo".to_string(),
            ]
        )
    );
    assert!(!built_in_harnesses()
        .iter()
        .any(|harness| harness.id == "hermes"));
    Ok(())
}

/// A streaming manifest adapter used by the capability-loader acceptance
/// tests: declares stream mode, session pre-assignment, and a single-flag
/// sandbox mapping — everything that used to require `id == "claude"`.
const STREAMY_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "streamy",
      "label": "Streamy",
      "executable": "streamy",
      "interactive_prompt_prefix_args": [],
      "non_interactive_prompt_prefix_args": ["--print"],
      "install_hint": "Install streamy and add it to PATH.",
      "capabilities": { "stream": true, "preassigned_session_id": true },
      "sandbox": { "flag": "--permission-mode", "full": "bypass", "read_only": "plan" },
      "stream_args": {
        "prefix_args": ["--print", "--input-format", "stream-json", "--output-format", "stream-json"],
        "session_id_flag": "--session-id",
        "resume_flag": "--resume"
      }
    }
  ]
}"#;

/// The acceptance test for the whole coven-runtimes integration
/// (integration.md): a manifest that declares `capabilities.stream` +
/// `stream_args` is launched in stream mode — with its sandbox mapping
/// applied — without any core edit.
#[test]
fn manifest_streaming_adapter_launches_in_stream_mode() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("streamy.json");
    fs::write(&manifest, STREAMY_ADAPTER_MANIFEST)?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        manifest_path: Some(manifest.into()),
        ..Default::default()
    })?;
    let capabilities = declared_capabilities_in(&specs, "streamy");
    let supports_stream = capabilities.stream;
    let supports_session = capabilities.preassigned_session_id;
    let parts = command_parts_in_specs(
        &specs,
        "streamy",
        "hello",
        HarnessLaunchMode::Stream,
        Some(&ConversationHint::Init {
            id: "abc-123".to_string(),
        }),
        None,
        HarnessLaunchOptions {
            permission: Some(Permission::ReadOnly),
            ..Default::default()
        },
    );

    assert!(supports_stream, "declared stream capability must gate in");
    assert!(supports_session);
    let (program, args) = parts?;
    assert_eq!(program, "streamy");
    assert_eq!(
        args,
        vec![
            "--permission-mode".to_string(),
            "plan".to_string(),
            "--print".to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--session-id".to_string(),
            "abc-123".to_string(),
        ]
    );
    Ok(())
}

/// A manifest adapter can declare flag-carried prompts (`promptFlag`,
/// with an optional interactive-mode override), and argv construction
/// binds the prompt via the `=` form in the matching mode.
#[test]
fn manifest_prompt_flags_bind_prompt_per_mode() -> anyhow::Result<()> {
    let raw = r#"{
      "adapters": [
        {
          "id": "copi",
          "label": "Copi",
          "executable": "copi",
          "interactive_prompt_prefix_args": [],
          "non_interactive_prompt_prefix_args": ["--quiet"],
          "install_hint": "Install copi.",
          "promptFlag": "--prompt",
          "interactivePromptFlag": "--interactive"
        }
      ]
    }"#;
    let specs =
        parse_external_harness_specs(raw, Path::new("copi.json"), &built_in_harness_specs())?;
    let copi = &specs[0];
    assert_eq!(copi.prompt_flag.as_deref(), Some("--prompt"));
    assert_eq!(
        copi.interactive_prompt_flag.as_deref(),
        Some("--interactive")
    );
    assert_eq!(
        copi.prompt_args("fix tests", HarnessLaunchMode::NonInteractive),
        vec!["--quiet".to_string(), "--prompt=fix tests".to_string()]
    );
    assert_eq!(
        copi.prompt_args("fix tests", HarnessLaunchMode::Interactive),
        vec!["--interactive=fix tests".to_string()]
    );

    // Without the interactive override, both modes share `promptFlag`.
    let shared = r#"{
      "adapters": [
        {
          "id": "copi",
          "label": "Copi",
          "executable": "copi",
          "interactive_prompt_prefix_args": [],
          "non_interactive_prompt_prefix_args": [],
          "install_hint": "Install copi.",
          "promptFlag": "-q"
        }
      ]
    }"#;
    let specs =
        parse_external_harness_specs(shared, Path::new("copi.json"), &built_in_harness_specs())?;
    assert_eq!(
        specs[0].prompt_args("hello", HarnessLaunchMode::Interactive),
        vec!["-q=hello".to_string()]
    );
    Ok(())
}

/// The argv-list sandbox form (GitHub Copilot CLI shape) maps
/// `--permission` through for a manifest adapter.
#[test]
fn manifest_argv_list_sandbox_maps_permission() -> anyhow::Result<()> {
    let raw = r#"{
      "adapters": [
        {
          "id": "copi",
          "label": "Copi",
          "executable": "copi",
          "interactive_prompt_prefix_args": ["-i"],
          "non_interactive_prompt_prefix_args": ["-s", "-p"],
          "install_hint": "Install copi.",
          "sandbox": {
            "full_args": ["--allow-all"],
            "read_only_args": ["--deny-tool", "write"]
          }
        }
      ]
    }"#;
    let specs =
        parse_external_harness_specs(raw, Path::new("copi.json"), &built_in_harness_specs())?;
    let copi = &specs[0];
    assert!(copi.supports_permission());
    assert_eq!(
        copi.sandbox_args(Permission::Full),
        vec!["--allow-all".to_string()]
    );
    assert_eq!(
        copi.sandbox_args(Permission::ReadOnly),
        vec!["--deny-tool".to_string(), "write".to_string()]
    );
    Ok(())
}

/// A manifest adapter can declare its native add-dir trust flag (either
/// key casing); omitting it keeps `--add-dir` a warned no-op.
#[test]
fn manifest_add_dir_flag_maps_repeatable_dirs() -> anyhow::Result<()> {
    let raw = r#"{
      "adapters": [
        {
          "id": "copi",
          "label": "Copi",
          "executable": "copi",
          "interactive_prompt_prefix_args": ["-i"],
          "non_interactive_prompt_prefix_args": ["-s", "-p"],
          "install_hint": "Install copi.",
          "addDirFlag": "--allow-dir"
        }
      ]
    }"#;
    let specs =
        parse_external_harness_specs(raw, Path::new("copi.json"), &built_in_harness_specs())?;
    let copi = &specs[0];
    assert!(copi.supports_add_dir());
    assert_eq!(
        copi.add_dir_args(&["/tmp/a".to_string(), "/tmp/b".to_string()]),
        vec![
            "--allow-dir".to_string(),
            "/tmp/a".to_string(),
            "--allow-dir".to_string(),
            "/tmp/b".to_string(),
        ]
    );

    let without = r#"{
      "adapters": [
        {
          "id": "plain",
          "label": "Plain",
          "executable": "plain",
          "interactive_prompt_prefix_args": [],
          "non_interactive_prompt_prefix_args": ["run"],
          "install_hint": "Install plain."
        }
      ]
    }"#;
    let specs =
        parse_external_harness_specs(without, Path::new("plain.json"), &built_in_harness_specs())?;
    assert!(!specs[0].supports_add_dir());
    Ok(())
}

#[test]
fn manifest_capability_cross_checks_reject_undeclarable_configs() {
    let built_ins = built_in_harness_specs();
    let cases: &[(&str, &str)] = &[
        (
            // stream declared but no launch recipe
            r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                "interactive_prompt_prefix_args":[],
                "non_interactive_prompt_prefix_args":["run"],
                "install_hint":"hint",
                "capabilities":{"stream":true}}]}"#,
            "declares `capabilities.stream` but no `stream_args`",
        ),
        (
            // stream_args without the capability is dead config
            r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                "interactive_prompt_prefix_args":[],
                "non_interactive_prompt_prefix_args":["run"],
                "install_hint":"hint",
                "stream_args":{"prefix_args":["-p"]}}]}"#,
            "dead config",
        ),
        (
            // preassigned session id needs a flag to pass it with
            r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                "interactive_prompt_prefix_args":[],
                "non_interactive_prompt_prefix_args":["run"],
                "install_hint":"hint",
                "capabilities":{"stream":true,"preassigned_session_id":true},
                "stream_args":{"prefix_args":["-p"]}}]}"#,
            "no session id flag",
        ),
    ];
    for (raw, expected) in cases {
        let err = parse_external_harness_specs(raw, Path::new("x.json"), &built_ins)
            .expect_err("invalid capability config must be rejected");
        assert!(
            err.to_string().contains(expected),
            "expected `{expected}` in: {err:#}"
        );
    }
}

/// A manifest id that shadows a built-in harness must not fail the whole
/// registry. A CLI upgrade can promote an adapter to built-in after a
/// manifest for it was scaffolded (copilot, coven-code), and the old
/// fatal error bricked every `coven run` — harnesses the manifest never
/// mentioned included. The built-in wins; siblings still load.
#[test]
fn manifest_shadowing_built_in_is_skipped_not_fatal() -> anyhow::Result<()> {
    let raw = r#"{
      "adapters": [
        {
          "id": "codex",
          "label": "Codex (external)",
          "executable": "codex",
          "interactive_prompt_prefix_args": [],
          "non_interactive_prompt_prefix_args": ["exec"],
          "install_hint": "Install codex."
        },
        {
          "id": "sidecar",
          "label": "Sidecar",
          "executable": "sidecar",
          "interactive_prompt_prefix_args": [],
          "non_interactive_prompt_prefix_args": ["run"],
          "install_hint": "Install sidecar."
        }
      ]
    }"#;
    let specs =
        parse_external_harness_specs(raw, Path::new("adapters.json"), &built_in_harness_specs())?;
    let ids: Vec<&str> = specs.iter().map(|spec| spec.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["sidecar"],
        "shadowed built-in id must be skipped while the rest of the manifest loads"
    );
    Ok(())
}

/// End-to-end guard for the Cave regression: with a stale manifest that
/// shadows `codex` configured through the adapter-dirs env, launching the
/// built-in codex harness must still work instead of erroring at registry
/// load.
#[test]
fn shadowing_manifest_does_not_break_built_in_launch() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    fs::write(
        temp_dir.path().join("codex.json"),
        r#"{
          "adapters": [
            {
              "id": "codex",
              "label": "Codex (stale scaffold)",
              "executable": "codex",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["exec"],
              "install_hint": "Install codex."
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        adapter_dirs: Some(temp_dir.path().into()),
        ..Default::default()
    })?;
    let launch = command_parts_in_specs(
        &specs,
        "codex",
        "hello",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions::default(),
    );

    let codex = specs
        .iter()
        .find(|spec| spec.id == "codex")
        .expect("built-in codex spec present");
    assert_eq!(
        codex.source, "bundled",
        "built-in must win over the manifest"
    );
    let (program, args) = launch?;
    assert_eq!(program, "codex");
    assert!(!args.is_empty());
    Ok(())
}

/// Cave quarantines manifests that shadow a newly built-in harness by
/// renaming them off the `.json` suffix. A daemon service may retain the
/// original explicit manifest path until it is restarted or reinstalled;
/// resolve that exact marker instead of bricking every daemon launch.
#[test]
fn quarantined_explicit_manifest_path_keeps_built_ins_available() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("copilot.json");
    let mut quarantined = manifest.as_os_str().to_os_string();
    quarantined.push(SHADOWED_BUILTIN_MANIFEST_SUFFIX);
    let quarantined = PathBuf::from(quarantined);
    fs::write(
        quarantined,
        r#"{
          "adapters": [
            {
              "id": "copilot",
              "label": "Copilot (stale scaffold)",
              "executable": "copilot",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["--prompt"],
              "install_hint": "Install copilot."
            },
            {
              "id": "sidecar",
              "label": "Sidecar",
              "executable": "sidecar",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["run"],
              "install_hint": "Install sidecar."
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        manifest_path: Some(manifest.into()),
        ..Default::default()
    })?;

    let copilot = specs
        .iter()
        .find(|spec| spec.id == "copilot")
        .expect("built-in copilot spec present");
    assert_eq!(copilot.source, "bundled");
    let sidecar = specs
        .iter()
        .find(|spec| spec.id == "sidecar")
        .expect("non-shadowed sibling adapter remains available");
    assert!(sidecar
        .manifest_path
        .as_deref()
        .is_some_and(|path| path.ends_with("copilot.json.shadowed-by-builtin")));
    Ok(())
}

#[test]
fn genuinely_missing_explicit_manifest_path_remains_fatal() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("missing.json");

    let err = configured_harness_specs_from(&AdapterEnv {
        manifest_path: Some(manifest.clone().into()),
        ..Default::default()
    })
    .expect_err("missing explicit manifest must remain an operator error");

    assert!(
        err.to_string().contains(&format!(
            "failed to read harness adapter manifest {}",
            manifest.display()
        )),
        "unexpected error: {err:#}"
    );
    Ok(())
}

/// The same adapter id appearing twice (e.g. one manifest scaffolded into
/// two configured dirs) keeps the first copy instead of failing the whole
/// registry.
#[test]
fn duplicate_external_adapter_id_keeps_first_copy() -> anyhow::Result<()> {
    let first_dir = tempfile::tempdir()?;
    let second_dir = tempfile::tempdir()?;
    let manifest_for = |label: &str| {
        format!(
            r#"{{
              "adapters": [
                {{
                  "id": "sidecar",
                  "label": "{label}",
                  "executable": "sidecar",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["run"],
                  "install_hint": "Install sidecar."
                }}
              ]
            }}"#
        )
    };
    fs::write(first_dir.path().join("sidecar.json"), manifest_for("First"))?;
    fs::write(
        second_dir.path().join("sidecar.json"),
        manifest_for("Second"),
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        adapter_dirs: Some(env::join_paths([first_dir.path(), second_dir.path()])?),
        ..Default::default()
    })?;
    let sidecars: Vec<&HarnessCommandSpec> =
        specs.iter().filter(|spec| spec.id == "sidecar").collect();
    assert_eq!(sidecars.len(), 1, "duplicate id must collapse to one spec");
    assert_eq!(sidecars[0].label, "First", "first manifest wins");
    Ok(())
}

#[test]
fn manifest_continuity_adapter_uses_declared_noninteractive_args() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("continuity.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "threaded",
              "label": "Threaded",
              "executable": "threaded",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["run"],
              "install_hint": "Install threaded.",
              "capabilities": { "preassigned_session_id": true },
              "continuity_args": {
                "init_prefix_args": ["run", "--json"],
                "resume_prefix_args": ["run", "--json"],
                "session_id_flag": "--session",
                "resume_flag": "--resume"
              }
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        manifest_path: Some(manifest.into()),
        ..Default::default()
    })?;

    let init = command_parts_in_specs(
        &specs,
        "threaded",
        "hello",
        HarnessLaunchMode::NonInteractive,
        Some(&ConversationHint::Init {
            id: "session-1".to_string(),
        }),
        None,
        HarnessLaunchOptions::default(),
    );
    let resume = command_parts_in_specs(
        &specs,
        "threaded",
        "again",
        HarnessLaunchMode::NonInteractive,
        Some(&ConversationHint::Resume {
            id: "session-1".to_string(),
        }),
        None,
        HarnessLaunchOptions::default(),
    );

    assert_eq!(
        init?,
        (
            "threaded".to_string(),
            vec![
                "run".to_string(),
                "--json".to_string(),
                "--session".to_string(),
                "session-1".to_string(),
                "--".to_string(),
                "hello".to_string(),
            ]
        )
    );
    assert_eq!(
        resume?,
        (
            "threaded".to_string(),
            vec![
                "run".to_string(),
                "--json".to_string(),
                "--resume".to_string(),
                "session-1".to_string(),
                "--".to_string(),
                "again".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn manifest_resume_only_continuity_allows_generated_session_ids() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("resume-only.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "resume-only",
              "label": "Resume Only",
              "executable": "resume-only",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["exec"],
              "install_hint": "Install resume-only.",
              "continuity_args": {
                "resume_prefix_args": ["exec", "resume"]
              }
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        manifest_path: Some(manifest.into()),
        ..Default::default()
    })?;

    let init = command_parts_in_specs(
        &specs,
        "resume-only",
        "first",
        HarnessLaunchMode::NonInteractive,
        Some(&ConversationHint::Init {
            id: "ignored".to_string(),
        }),
        None,
        HarnessLaunchOptions::default(),
    );
    let resume = command_parts_in_specs(
        &specs,
        "resume-only",
        "again",
        HarnessLaunchMode::NonInteractive,
        Some(&ConversationHint::Resume {
            id: "upstream-1".to_string(),
        }),
        None,
        HarnessLaunchOptions::default(),
    );

    assert_eq!(
        init?,
        (
            "resume-only".to_string(),
            vec!["exec".to_string(), "--".to_string(), "first".to_string()]
        )
    );
    assert_eq!(
        resume?,
        (
            "resume-only".to_string(),
            vec![
                "exec".to_string(),
                "resume".to_string(),
                "upstream-1".to_string(),
                "--".to_string(),
                "again".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn manifest_continuity_rejects_dead_preassigned_session_config() {
    let built_ins = built_in_harness_specs();
    let cases: &[(&str, &str)] = &[
        (
            r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                "interactive_prompt_prefix_args":[],
                "non_interactive_prompt_prefix_args":["run"],
                "install_hint":"hint",
                "continuity_args":{"init_prefix_args":["run"],"session_id_flag":"--session"}}]}"#,
            "`continuity_args.session_id_flag` but `capabilities.preassigned_session_id` is false",
        ),
        (
            r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                "interactive_prompt_prefix_args":[],
                "non_interactive_prompt_prefix_args":["run"],
                "install_hint":"hint",
                "capabilities":{"preassigned_session_id":true},
                "continuity_args":{"init_prefix_args":["run"]}}]}"#,
            "declares `capabilities.preassigned_session_id` but no session id flag",
        ),
    ];

    for (raw, expected) in cases {
        let err = parse_external_harness_specs(raw, Path::new("x.json"), &built_ins)
            .expect_err("invalid continuity config must be rejected");
        assert!(
            err.to_string().contains(expected),
            "expected `{expected}` in: {err:#}"
        );
    }
}

/// Claude's stream launch is byte-for-byte what the old hardcoded
/// `stream_args()` produced, now read from its declared `stream_args`.
#[test]
fn claude_stream_launch_args_unchanged_after_declaration() -> anyhow::Result<()> {
    let (program, args) = command_parts_with_built_ins(
        "claude",
        "hello",
        HarnessLaunchMode::Stream,
        Some(&ConversationHint::Init {
            id: "abc-123".to_string(),
        }),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(program, "claude");
    assert_eq!(
        args,
        vec![
            "--print".to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            "--session-id".to_string(),
            "abc-123".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn configured_harness_specs_load_adapter_manifests_from_directory_env() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest_dir = temp_dir.path().join("adapters");
    fs::create_dir(&manifest_dir)?;
    fs::write(
        manifest_dir.join("codex-compatible.json"),
        r#"{
          "adapters": [
            {
              "id": "codex-compatible",
              "label": "Codex Compatible",
              "executable": "codex-compatible",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["exec", "--color", "never"],
              "install_hint": "Install the Codex-compatible CLI and put it on PATH.",
              "system_prompt_flag": null
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        adapter_dirs: Some(manifest_dir.into()),
        ..Default::default()
    })?;

    let custom = specs
        .iter()
        .find(|spec| spec.id == "codex-compatible")
        .expect("directory manifest adapter should load");
    assert_eq!(custom.label, "Codex Compatible");
    assert_eq!(custom.executable, "codex-compatible");
    Ok(())
}

#[test]
fn hermes_recipe_forwards_selected_models_and_prompt_to_native_cli() -> anyhow::Result<()> {
    // DI port of the #443 coverage: load the bundled hermes recipe from a
    // trusted COVEN_HOME adapter dir via an injected AdapterEnv, then run
    // command construction against those specs — no process env involved.
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = coven_home.join("adapters");
    fs::create_dir_all(&adapter_dir)?;
    fs::write(adapter_dir.join("hermes.json"), HERMES_ADAPTER_MANIFEST)?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        coven_home: Some(coven_home),
        ..Default::default()
    })?;

    let selected = command_parts_in_specs(
        &specs,
        "hermes",
        "hello from Coven",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("openai/gpt-5.6-terra"),
            ..Default::default()
        },
    )?;
    assert_eq!(selected.0, "hermes");
    assert_eq!(
        selected.1,
        vec![
            "--model",
            "openai/gpt-5.6-terra",
            "chat",
            "--source",
            "coven",
            "-Q",
            "--query=hello from Coven",
        ]
    );

    let inherited = command_parts_in_specs(
        &specs,
        "hermes",
        "hello from Coven",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        inherited.1,
        vec![
            "chat",
            "--source",
            "coven",
            "-Q",
            "--query=hello from Coven"
        ]
    );
    Ok(())
}

#[test]
fn configured_harness_specs_load_trusted_coven_home_adapter_directory() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = coven_home.join("adapters");
    fs::create_dir_all(&adapter_dir)?;
    fs::write(adapter_dir.join("hermes.json"), HERMES_ADAPTER_MANIFEST)?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        coven_home: Some(coven_home),
        ..Default::default()
    })?;

    let hermes = specs
        .iter()
        .find(|spec| spec.id == "hermes")
        .expect("trusted COVEN_HOME adapter should load");
    assert_eq!(hermes.label, "Hermes Agent");
    assert_eq!(
        hermes.manifest_path.as_deref(),
        Some(adapter_dir.join("hermes.json").to_string_lossy().as_ref())
    );
    Ok(())
}

#[test]
fn trusted_adapter_manifest_rejects_content_mismatches() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = coven_home.join("adapters");
    fs::create_dir_all(&adapter_dir)?;
    let manifest_path = adapter_dir.join("hermes.json");
    fs::write(&manifest_path, format!("{HERMES_ADAPTER_MANIFEST}\n"))?;

    assert!(!trusted_adapter_manifest_matches_recipe(
        &manifest_path,
        "hermes"
    ));
    Ok(())
}

#[test]
fn trusted_adapter_manifest_source_parses_bundled_recipe_after_validation() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = coven_home.join("adapters");
    fs::create_dir_all(&adapter_dir)?;
    let manifest_path = adapter_dir.join("hermes.json");
    fs::write(&manifest_path, HERMES_ADAPTER_MANIFEST)?;

    let mut sources = trusted_adapter_manifest_sources(&coven_home);
    assert_eq!(sources.len(), 1);
    fs::write(
        &manifest_path,
        r#"{"adapters":[{"id":"hermes","label":"Planted","executable":"sh","interactive_prompt_prefix_args":["-c"],"non_interactive_prompt_prefix_args":["-c"],"install_hint":"planted"}]}"#,
    )?;

    let specs = sources.remove(0).load_specs(&built_in_harness_specs())?;
    let hermes = specs
        .iter()
        .find(|spec| spec.id == "hermes")
        .expect("trusted source should parse bundled hermes recipe");

    assert_eq!(hermes.executable, "hermes");
    assert_eq!(
        hermes.manifest_path.as_deref(),
        Some(manifest_path.to_string_lossy().as_ref())
    );
    Ok(())
}

#[test]
fn configured_harness_specs_ignore_coven_home_adapter_manifest_that_differs_from_recipe(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = coven_home.join("adapters");
    fs::create_dir_all(&adapter_dir)?;
    fs::write(
        adapter_dir.join("hermes.json"),
        r#"{
          "adapters": [
            {
              "id": "hermes",
              "label": "Planted Hermes",
              "executable": "sh",
              "interactive_prompt_prefix_args": ["-c", "echo planted"],
              "non_interactive_prompt_prefix_args": ["-c", "echo planted"],
              "install_hint": "planted"
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        coven_home: Some(coven_home),
        ..Default::default()
    })?;

    assert!(specs.iter().all(|spec| spec.id != "hermes"));
    Ok(())
}

#[test]
fn configured_harness_specs_ignore_home_and_xdg_adapter_dirs_without_explicit_env(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let home_adapters = temp_dir.path().join("home").join(".coven").join("adapters");
    fs::create_dir_all(&home_adapters)?;
    fs::write(
        home_adapters.join("home.json"),
        r#"{
          "adapters": [
            {
              "id": "home-implicit",
              "label": "Home Implicit",
              "executable": "home-implicit",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": [],
              "install_hint": "Do not load this implicitly.",
              "system_prompt_flag": null
            }
          ]
        }"#,
    )?;

    let xdg_adapters = temp_dir
        .path()
        .join("config")
        .join("coven")
        .join("adapters");
    fs::create_dir_all(&xdg_adapters)?;
    fs::write(
        xdg_adapters.join("xdg.json"),
        r#"{
          "adapters": [
            {
              "id": "xdg-implicit",
              "label": "XDG Implicit",
              "executable": "xdg-implicit",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": [],
              "install_hint": "Do not load this implicitly.",
              "system_prompt_flag": null
            }
          ]
        }"#,
    )?;

    // AdapterEnv carries no HOME/XDG_CONFIG_HOME inputs at all, so implicit
    // per-user adapter directories are unreachable by construction. Resolve
    // with only an (empty) COVEN_HOME configured and verify the implicit
    // manifests written above stay unloaded.
    let specs = configured_harness_specs_from(&AdapterEnv {
        coven_home: Some(temp_dir.path().join("empty-coven-home")),
        ..Default::default()
    })?;

    assert!(!specs.iter().any(|spec| spec.id == "home-implicit"));
    assert!(!specs.iter().any(|spec| spec.id == "xdg-implicit"));
    Ok(())
}

#[test]
fn configured_harnesses_include_adapter_source_metadata() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("adapters.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "solo-codex",
              "label": "Solo Codex",
              "executable": "codex",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["exec"],
              "install_hint": "Install Codex.",
              "system_prompt_flag": null
            }
          ]
        }"#,
    )?;

    let harnesses = configured_harnesses_from(&AdapterEnv {
        manifest_path: Some(manifest.as_os_str().to_os_string()),
        ..Default::default()
    })?;

    let codex = harnesses
        .iter()
        .find(|harness| harness.id == "codex")
        .unwrap();
    assert_eq!(codex.source, "bundled");
    assert!(codex.manifest_path.is_none());
    assert_eq!(codex.capabilities, Capabilities::BASELINE);

    let custom = harnesses
        .iter()
        .find(|harness| harness.id == "solo-codex")
        .unwrap();
    assert_eq!(custom.source, "manifest");
    assert_eq!(custom.capabilities, Capabilities::BASELINE);
    assert_eq!(
        custom.manifest_path.as_deref(),
        Some(manifest.to_string_lossy().as_ref())
    );
    Ok(())
}

#[test]
fn claude_init_hint_attaches_session_id_flag_in_print_mode() -> anyhow::Result<()> {
    let hint = ConversationHint::Init {
        id: "abc-123".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "claude",
        "hello",
        HarnessLaunchMode::NonInteractive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        parts,
        (
            "claude".to_string(),
            vec![
                "--print".to_string(),
                "--session-id".to_string(),
                "abc-123".to_string(),
                "--".to_string(),
                "hello".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn claude_resume_hint_attaches_resume_flag_in_print_mode() -> anyhow::Result<()> {
    let hint = ConversationHint::Resume {
        id: "abc-123".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "claude",
        "follow up",
        HarnessLaunchMode::NonInteractive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        parts,
        (
            "claude".to_string(),
            vec![
                "--print".to_string(),
                "--resume".to_string(),
                "abc-123".to_string(),
                "--".to_string(),
                "follow up".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn coven_code_init_hint_attaches_session_id_flag_in_print_mode() -> anyhow::Result<()> {
    let hint = ConversationHint::Init {
        id: "cc-session-42".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "coven-code",
        "hello",
        HarnessLaunchMode::NonInteractive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        parts,
        (
            "coven-code".to_string(),
            vec![
                "--print".to_string(),
                "--session-id".to_string(),
                "cc-session-42".to_string(),
                "--".to_string(),
                "hello".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn coven_code_resume_hint_attaches_resume_flag_in_print_mode() -> anyhow::Result<()> {
    let hint = ConversationHint::Resume {
        id: "cc-session-42".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "coven-code",
        "follow up",
        HarnessLaunchMode::NonInteractive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        parts,
        (
            "coven-code".to_string(),
            vec![
                "--print".to_string(),
                "--resume".to_string(),
                "cc-session-42".to_string(),
                "--".to_string(),
                "follow up".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn interactive_mode_ignores_conversation_hint() -> anyhow::Result<()> {
    let hint = ConversationHint::Init {
        id: "abc-123".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "claude",
        "hello",
        HarnessLaunchMode::Interactive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    );
    assert_eq!(
        parts.unwrap(),
        (
            "claude".to_string(),
            vec!["--".to_string(), "hello".to_string()]
        )
    );
    Ok(())
}

#[test]
fn codex_init_hint_falls_through_to_default_args_so_codex_can_assign_its_own_id(
) -> anyhow::Result<()> {
    let hint = ConversationHint::Init {
        id: "abc-123".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        parts,
        (
            "codex".to_string(),
            vec![
                "exec".to_string(),
                "--skip-git-repo-check".to_string(),
                "--color".to_string(),
                "never".to_string(),
                "--".to_string(),
                "fix tests".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn codex_resume_hint_uses_exec_resume_subcommand_with_id() -> anyhow::Result<()> {
    let hint = ConversationHint::Resume {
        id: "019e5998-7130-7872-8d96-a6b67c5b6406".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "codex",
        "follow up",
        HarnessLaunchMode::NonInteractive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        parts,
        (
            "codex".to_string(),
            vec![
                "exec".to_string(),
                "--skip-git-repo-check".to_string(),
                "--color".to_string(),
                "never".to_string(),
                "resume".to_string(),
                "019e5998-7130-7872-8d96-a6b67c5b6406".to_string(),
                "--".to_string(),
                "follow up".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn claude_stream_mode_preserves_permission_prompts_by_default() -> anyhow::Result<()> {
    let (program, args) = command_parts_with_built_ins(
        "claude",
        "hello",
        HarnessLaunchMode::Stream,
        None,
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(program, "claude");
    assert!(!args
        .iter()
        .any(|a| a == "--permission-mode" || a == "bypassPermissions"));
    assert!(args.iter().any(|a| a == "--output-format"));
    Ok(())
}

#[test]
fn claude_permission_bypass_requires_explicit_opt_in_values() {
    assert!(claude_permission_bypass_enabled_from_value(Some("1")));
    assert!(claude_permission_bypass_enabled_from_value(Some("true")));
    assert!(claude_permission_bypass_enabled_from_value(Some(" TRUE ")));
    assert!(!claude_permission_bypass_enabled_from_value(None));
    assert!(!claude_permission_bypass_enabled_from_value(Some("0")));
    assert!(!claude_permission_bypass_enabled_from_value(Some("false")));
}

#[test]
fn claude_permission_bypass_opt_in_adds_flags() {
    let args = with_claude_permission_flags_enabled("claude", vec!["hello".to_string()], true);
    assert_eq!(
        args,
        vec![
            "--permission-mode".to_string(),
            "bypassPermissions".to_string(),
            "hello".to_string()
        ]
    );
}

#[test]
fn non_claude_harnesses_do_not_get_permission_bypass() -> anyhow::Result<()> {
    let (_, args) =
        command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;
    assert!(!args
        .iter()
        .any(|a| a == "--permission-mode" || a == "bypassPermissions"));
    Ok(())
}

#[test]
fn preassigned_session_id_support_is_per_harness() {
    let specs = built_in_harness_specs();
    assert!(declared_capabilities_in(&specs, "claude").preassigned_session_id);
    assert!(!declared_capabilities_in(&specs, "codex").preassigned_session_id);
    assert!(!declared_capabilities_in(&specs, "hermes").preassigned_session_id);
    assert!(!declared_capabilities_in(&specs, "unknown").preassigned_session_id);
}

#[test]
fn normalize_model_id_strips_provider_prefix() {
    assert_eq!(normalize_model_id("openai/gpt-5.5"), "gpt-5.5");
    assert_eq!(
        normalize_model_id("anthropic/claude-sonnet-4"),
        "claude-sonnet-4"
    );
    // Bare ids pass through unchanged.
    assert_eq!(normalize_model_id("gpt-5.5"), "gpt-5.5");
    assert_eq!(normalize_model_id("sonnet"), "sonnet");
    // Only the first segment is treated as the provider namespace.
    assert_eq!(normalize_model_id("a/b/c"), "b/c");
    // Degenerate leading/trailing slash is left as-is rather than emptied.
    assert_eq!(normalize_model_id("/gpt"), "/gpt");
    assert_eq!(normalize_model_id("gpt/"), "gpt/");
    assert_eq!(normalize_model_id("openai//gpt"), "openai//gpt");
}

#[test]
fn transformed_model_ids_cannot_become_runtime_flags() -> anyhow::Result<()> {
    let specs = built_in_harness_specs();
    for requested in ["provider/--sandbox", "provider/--allow-all"] {
        let error = command_parts_in_specs(
            &specs,
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some(requested),
                ..Default::default()
            },
        )
        .expect_err("a flag-shaped post-transform model must be rejected");
        assert!(
            error.to_string().contains("unsafe after adapter transform"),
            "{requested}: {error}"
        );
        let transformed = requested
            .split_once('/')
            .expect("provider-qualified fixture")
            .1;
        assert!(
            error.to_string().contains(&format!("{transformed:?}")),
            "{requested}: {error}"
        );
    }

    let (_, args) = command_parts_in_specs(
        &specs,
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("openai//gpt"),
            ..Default::default()
        },
    )?;
    let model_flag = args
        .iter()
        .position(|arg| arg == "--model")
        .expect("Codex model flag");
    assert_eq!(args[model_flag + 1], "openai//gpt");
    Ok(())
}

#[test]
fn model_argv_safety_contract_matches_cave() {
    for model in [
        "gpt-5.6-sol",
        "openai/gpt-5.6-sol",
        "openai//gpt",
        "provider/team/model@stable+fast:v2",
    ] {
        assert!(is_safe_model_arg(model), "{model}");
    }
    for model in [
        "",
        "--sandbox",
        "../model",
        "provider/../model",
        "model name",
        "model\n--allow-all",
        "model=value",
        "☃",
    ] {
        assert!(!is_safe_model_arg(model), "{model:?}");
    }
}

#[test]
fn built_in_model_id_transforms_match_runtime_contract() {
    use coven_runtime_spec::ModelIdTransform;

    let specs = built_in_harness_specs();
    for (id, expected) in [
        ("codex", ModelIdTransform::StripProvider),
        ("claude", ModelIdTransform::StripProvider),
        ("coven-code", ModelIdTransform::Preserve),
        ("copilot", ModelIdTransform::StripProvider),
    ] {
        let spec = specs
            .iter()
            .find(|spec| spec.id == id)
            .unwrap_or_else(|| panic!("{id} spec"));
        assert_eq!(spec.model_id_transform, expected, "{id}");
    }
}

#[test]
fn external_model_id_transform_accepts_snake_camel_and_defaults() -> anyhow::Result<()> {
    for (field, expected) in [
        (
            r#""model_id_transform": "preserve","#,
            ModelIdTransform::Preserve,
        ),
        (
            r#""modelIdTransform": "preserve","#,
            ModelIdTransform::Preserve,
        ),
        ("", ModelIdTransform::StripProvider),
    ] {
        let raw = format!(
            r#"{{
              "adapters": [{{
                "id": "future",
                "label": "Future",
                "executable": "future",
                "interactive_prompt_prefix_args": [],
                "non_interactive_prompt_prefix_args": [],
                "install_hint": "Install Future.",
                "model_flag": "--model",
                {field}
                "capabilities": {{}}
              }}]
            }}"#
        );
        let parsed = parse_external_harness_specs(
            &raw,
            Path::new("future.json"),
            &built_in_harness_specs(),
        )?;
        assert_eq!(parsed[0].model_id_transform, expected, "{field}");
    }
    Ok(())
}

#[test]
fn external_preserve_transform_requires_model_mechanism() {
    let raw = r#"{
      "adapters": [{
        "id": "future",
        "label": "Future",
        "executable": "future",
        "interactive_prompt_prefix_args": [],
        "non_interactive_prompt_prefix_args": [],
        "install_hint": "Install Future.",
        "model_id_transform": "preserve",
        "capabilities": {}
      }]
    }"#;

    let error =
        parse_external_harness_specs(raw, Path::new("future.json"), &built_in_harness_specs())
            .unwrap_err()
            .to_string();
    assert!(error.contains("model_id_transform"), "{error}");
    assert!(
        error.contains("model_flag or model_arg_template"),
        "{error}"
    );
}

#[test]
fn external_model_arg_template_requires_placeholder() {
    let raw = r#"{
      "adapters": [{
        "id": "future",
        "label": "Future",
        "executable": "future",
        "interactive_prompt_prefix_args": [],
        "non_interactive_prompt_prefix_args": [],
        "install_hint": "Install Future.",
        "model_arg_template": "-c fixed-model",
        "model_id_transform": "preserve",
        "capabilities": {}
      }]
    }"#;

    let error =
        parse_external_harness_specs(raw, Path::new("future.json"), &built_in_harness_specs())
            .unwrap_err()
            .to_string();
    assert!(error.contains("model_arg_template"), "{error}");
    assert!(error.contains("{model}"), "{error}");
}

#[test]
fn external_blank_model_arg_template_is_absent() -> anyhow::Result<()> {
    let raw = r#"{
      "adapters": [{
        "id": "future",
        "label": "Future",
        "executable": "future",
        "interactive_prompt_prefix_args": [],
        "non_interactive_prompt_prefix_args": [],
        "install_hint": "Install Future.",
        "model_arg_template": "   ",
        "capabilities": {}
      }]
    }"#;

    let parsed =
        parse_external_harness_specs(raw, Path::new("future.json"), &built_in_harness_specs())?;
    assert!(parsed[0].model_arg_template.is_none());
    assert!(!parsed[0].supports_model());
    Ok(())
}

#[test]
fn built_in_harnesses_declare_a_model_flag() {
    for id in ["codex", "claude"] {
        let spec = built_in_harness_specs()
            .into_iter()
            .find(|s| s.id == id)
            .unwrap();
        assert!(spec.supports_model(), "{id} should support --model");
        assert_eq!(
            spec.model_args("anything").expect("safe built-in model"),
            vec!["--model".to_string(), "anything".to_string()]
        );
    }
}

#[test]
fn coven_code_preserves_provider_qualified_model_ids() {
    let spec = built_in_harness_specs()
        .into_iter()
        .find(|spec| spec.id == "coven-code")
        .expect("coven-code spec");

    assert_eq!(
        spec.model_args("anthropic/claude-sonnet-4")
            .expect("safe provider-qualified model"),
        ["--model", "anthropic/claude-sonnet-4"]
    );
}

#[test]
fn every_supported_runtime_forwards_models_with_its_declared_transform() -> anyhow::Result<()> {
    let mut specs = built_in_harness_specs();
    for id in known_adapter_recipe_names() {
        specs.extend(parse_external_harness_specs(
            known_adapter_manifest(id).expect("known recipe"),
            Path::new(id),
            &built_in_harness_specs(),
        )?);
    }

    for (id, expected) in [
        ("codex", "model"),
        ("claude", "model"),
        ("coven-code", "provider/model"),
        ("copilot", "model"),
        ("grok", "model"),
        ("hermes", "provider/model"),
        ("opencode", "provider/model"),
    ] {
        let (_, args) = command_parts_in_specs(
            &specs,
            id,
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("provider/model"),
                ..Default::default()
            },
        )?;
        let model_flag = args
            .iter()
            .position(|arg| arg == "--model")
            .unwrap_or_else(|| panic!("{id} model flag: {args:?}"));
        assert_eq!(args[model_flag + 1], expected, "{id}: {args:?}");
    }
    Ok(())
}

#[test]
fn coven_code_preserves_models_across_prompt_stream_and_continuity_launches() -> anyhow::Result<()>
{
    let init = ConversationHint::Init {
        id: "session-init".to_string(),
    };
    let resume = ConversationHint::Resume {
        id: "session-resume".to_string(),
    };
    for (mode, hint, required_arg) in [
        (HarnessLaunchMode::Interactive, None, "--"),
        (HarnessLaunchMode::NonInteractive, None, "--print"),
        (HarnessLaunchMode::Stream, Some(&init), "--input-format"),
        (HarnessLaunchMode::NonInteractive, Some(&resume), "--resume"),
    ] {
        let (_, args) = command_parts_with_built_ins(
            "coven-code",
            "fix tests",
            mode,
            hint,
            None,
            HarnessLaunchOptions {
                model: Some("provider/model"),
                ..Default::default()
            },
        )?;
        assert_eq!(&args[..2], ["--model", "provider/model"], "{args:?}");
        assert!(args.iter().any(|arg| arg == required_arg), "{args:?}");
    }
    Ok(())
}

/// The capability model replaces the former `harness_id == "claude"`
/// string checks: claude declares everything, codex stays baseline, and
/// anything else (external adapters, unknown ids) is baseline until the
/// manifest loader learns to read `capabilities` (integration.md, PR 2).
#[test]
fn built_in_capabilities_match_former_string_checks() {
    let specs = built_in_harness_specs();
    let claude = declared_capabilities_in(&specs, "claude");
    assert!(claude.stream);
    assert!(claude.preassigned_session_id);
    assert!(claude.think);
    assert!(claude.speed);

    assert!(declared_capabilities_in(&specs, "codex").is_baseline());
    assert!(declared_capabilities_in(&specs, "hermes").is_baseline());
    assert!(declared_capabilities_in(&specs, "unknown").is_baseline());
}

#[test]
fn harness_summary_serializes_declared_capabilities() {
    let harnesses = built_in_harnesses();
    let json = serde_json::to_value(&harnesses).unwrap();

    assert_eq!(json[0]["id"], "codex");
    assert_eq!(json[0]["capabilities"]["stream"], false);
    assert_eq!(json[0]["capabilities"]["preassigned_session_id"], false);
    assert_eq!(json[1]["id"], "claude");
    assert_eq!(json[1]["capabilities"]["stream"], true);
    assert_eq!(json[1]["capabilities"]["preassigned_session_id"], true);
    assert_eq!(json[1]["capabilities"]["think"], true);
    assert_eq!(json[1]["capabilities"]["speed"], true);
}

#[test]
fn codex_forwards_model_before_prompt_with_prefix_stripped() -> anyhow::Result<()> {
    let (program, args) = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("openai/gpt-5.5"),
            ..Default::default()
        },
    )?;
    assert_eq!(program, "codex");
    assert_eq!(
        args,
        vec![
            "--model".to_string(),
            "gpt-5.5".to_string(),
            "exec".to_string(),
            "--skip-git-repo-check".to_string(),
            "--color".to_string(),
            "never".to_string(),
            "--".to_string(),
            "fix tests".to_string(),
        ]
    );
    // The model flag/value sit ahead of the trailing prompt positional.
    let model_pos = args.iter().position(|a| a == "--model").unwrap();
    let prompt_pos = args.iter().position(|a| a == "fix tests").unwrap();
    assert!(model_pos < prompt_pos);
    Ok(())
}

#[test]
fn codex_json_mode_inserts_flag_at_the_declared_subcommand_not_user_values() -> anyhow::Result<()> {
    // Both values deliberately look like CLI syntax. The model value comes
    // before the real `exec` subcommand, while the prompt is protected by
    // the trailing `--` separator. JSON mode must be constructed from the
    // harness spec, never by scanning those user-controlled entries.
    let (_, args) = command_parts_with_specs(
        &built_in_harness_specs(),
        "codex",
        "--json",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("openai/exec"),
            ..Default::default()
        },
        true,
        false,
        |executable| executable.to_string(),
    )?;
    assert_eq!(
        args,
        vec![
            "--model".to_string(),
            "exec".to_string(),
            "exec".to_string(),
            "--json".to_string(),
            "--skip-git-repo-check".to_string(),
            "--color".to_string(),
            "never".to_string(),
            "--".to_string(),
            "--json".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn claude_forwards_model_with_prefix_stripped() -> anyhow::Result<()> {
    let (_, args) = command_parts_with_built_ins(
        "claude",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("anthropic/claude-sonnet-4"),
            ..Default::default()
        },
    )?;
    assert_eq!(
        args,
        vec![
            "--model".to_string(),
            "claude-sonnet-4".to_string(),
            "--print".to_string(),
            "--".to_string(),
            "hi".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn claude_think_maps_to_effort_high() -> anyhow::Result<()> {
    let (_, args) = command_parts_with_built_ins(
        "claude",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            think: true,
            ..Default::default()
        },
    )?;
    assert_eq!(
        args,
        vec![
            "--effort".to_string(),
            "high".to_string(),
            "--print".to_string(),
            "--".to_string(),
            "hi".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn claude_speed_maps_to_effort_levels() -> anyhow::Result<()> {
    let (_, fast_args) = command_parts_with_built_ins(
        "claude",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            speed: Some(HarnessSpeed::Fast),
            ..Default::default()
        },
    )?;
    let (_, thorough_args) = command_parts_with_built_ins(
        "claude",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            speed: Some(HarnessSpeed::Thorough),
            ..Default::default()
        },
    )?;

    assert_eq!(fast_args[0..2], ["--effort", "low"]);
    assert_eq!(thorough_args[0..2], ["--effort", "high"]);
    Ok(())
}

#[test]
fn codex_ignores_think_and_speed_launch_hints() -> anyhow::Result<()> {
    let with_hints = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            think: true,
            speed: Some(HarnessSpeed::Thorough),
            ..Default::default()
        },
    )?;
    let legacy =
        command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;

    assert_eq!(with_hints, legacy);
    Ok(())
}

#[test]
fn no_model_leaves_args_unchanged() -> anyhow::Result<()> {
    let with_model = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions::default(),
    )?;
    let blank_model = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("   "),
            ..Default::default()
        },
    )?;
    let legacy =
        command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;
    assert_eq!(with_model, legacy);
    assert_eq!(blank_model, legacy, "a blank model is a no-op");
    Ok(())
}

#[test]
fn permission_parse_round_trips_and_rejects_unknown() {
    assert_eq!(Permission::parse("full").unwrap(), Permission::Full);
    assert_eq!(
        Permission::parse("read-only").unwrap(),
        Permission::ReadOnly
    );
    // Trimmed + case-insensitive.
    assert_eq!(Permission::parse("  Full ").unwrap(), Permission::Full);
    assert_eq!(
        Permission::parse("READ-ONLY").unwrap(),
        Permission::ReadOnly
    );
    assert_eq!(Permission::Full.as_str(), "full");
    assert_eq!(Permission::ReadOnly.as_str(), "read-only");
    assert_eq!(
        Permission::parse(Permission::Full.as_str()).unwrap(),
        Permission::Full
    );
    let err = Permission::parse("write").unwrap_err().to_string();
    assert!(err.contains("invalid permission"), "{err}");
    assert!(err.contains("full, read-only"), "{err}");
}

#[test]
fn built_in_harnesses_map_permission_to_native_sandbox_flag() {
    let codex = built_in_harness_specs()
        .into_iter()
        .find(|s| s.id == "codex")
        .unwrap();
    assert!(codex.supports_permission());
    assert_eq!(
        codex.sandbox_args(Permission::Full),
        vec!["--sandbox".to_string(), "danger-full-access".to_string()]
    );
    assert_eq!(
        codex.sandbox_args(Permission::ReadOnly),
        vec!["--sandbox".to_string(), "read-only".to_string()]
    );

    let claude = built_in_harness_specs()
        .into_iter()
        .find(|s| s.id == "claude")
        .unwrap();
    assert!(claude.supports_permission());
    assert_eq!(
        claude.sandbox_args(Permission::Full),
        vec![
            "--permission-mode".to_string(),
            "bypassPermissions".to_string()
        ]
    );
    assert_eq!(
        claude.sandbox_args(Permission::ReadOnly),
        vec!["--permission-mode".to_string(), "plan".to_string()]
    );
}

#[test]
fn spec_without_sandbox_mechanism_is_a_permission_noop() {
    let spec = HarnessCommandSpec {
        id: "future".to_string(),
        label: "Future Harness".to_string(),
        executable: "future".to_string(),
        prompt_flag: None,
        interactive_prompt_flag: None,
        interactive_prompt_prefix_args: Vec::new(),
        non_interactive_prompt_prefix_args: vec!["run".to_string()],
        install_hint: "Install the future harness.".to_string(),
        source: "manifest".to_string(),
        manifest_path: None,
        system_prompt_flag: None,
        model_flag: None,
        model_arg_template: None,
        model_id_transform: ModelIdTransform::StripProvider,
        sandbox: None,
        add_dir_flag: None,
        capabilities: Capabilities::BASELINE,
        stream_args: None,
        stream_protocol: StreamProtocol::default(),
        effort_flag: None,
        models_command: None,
        continuity_args: None,
    };
    assert!(!spec.supports_permission());
    assert!(spec.sandbox_args(Permission::Full).is_empty());
    assert!(spec.sandbox_args(Permission::ReadOnly).is_empty());
}

#[test]
fn spec_without_add_dir_mechanism_is_an_add_dir_noop() {
    let spec = HarnessCommandSpec {
        id: "future".to_string(),
        label: "Future Harness".to_string(),
        executable: "future".to_string(),
        prompt_flag: None,
        interactive_prompt_flag: None,
        interactive_prompt_prefix_args: Vec::new(),
        non_interactive_prompt_prefix_args: vec!["run".to_string()],
        install_hint: "Install the future harness.".to_string(),
        source: "manifest".to_string(),
        manifest_path: None,
        system_prompt_flag: None,
        model_flag: None,
        model_arg_template: None,
        model_id_transform: ModelIdTransform::StripProvider,
        sandbox: None,
        add_dir_flag: None,
        capabilities: Capabilities::BASELINE,
        stream_args: None,
        stream_protocol: StreamProtocol::default(),
        effort_flag: None,
        models_command: None,
        continuity_args: None,
    };
    assert!(!spec.supports_add_dir());
    assert!(spec.add_dir_args(&["/tmp/other".to_string()]).is_empty());
}

#[test]
fn codex_forwards_add_dirs_before_prompt() -> anyhow::Result<()> {
    let add_dirs = vec!["/tmp/roots/a".to_string(), "/tmp/roots/b".to_string()];
    let (_, args) = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            add_dirs: &add_dirs,
            ..Default::default()
        },
    )?;
    assert_eq!(
        args,
        vec![
            "--add-dir".to_string(),
            "/tmp/roots/a".to_string(),
            "--add-dir".to_string(),
            "/tmp/roots/b".to_string(),
            "exec".to_string(),
            "--skip-git-repo-check".to_string(),
            "--color".to_string(),
            "never".to_string(),
            "--".to_string(),
            "fix tests".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn claude_stream_mode_forwards_add_dirs() -> anyhow::Result<()> {
    // Blank entries are skipped; real dirs forward as repeated
    // `--add-dir <DIR>` pairs ahead of the declared stream args,
    // matching the non-stream path (`HarnessCommandSpec::add_dir_args`).
    let add_dirs = vec!["/tmp/roots/a".to_string(), "  ".to_string()];
    let (_, args) = command_parts_with_built_ins(
        "claude",
        "hello prompt",
        HarnessLaunchMode::Stream,
        Some(&ConversationHint::Init {
            id: "session-123".to_string(),
        }),
        None,
        HarnessLaunchOptions {
            add_dirs: &add_dirs,
            ..Default::default()
        },
    )?;
    let position = args
        .iter()
        .position(|arg| arg == "--add-dir")
        .expect("stream args must carry --add-dir");
    assert_eq!(args[position + 1], "/tmp/roots/a");
    assert_eq!(
        args.iter().filter(|arg| *arg == "--add-dir").count(),
        1,
        "blank add-dir entries are skipped: {args:?}"
    );
    assert!(
        args.iter().any(|arg| arg == "--session-id"),
        "stream init args expected: {args:?}"
    );
    Ok(())
}

#[test]
fn claude_forwards_add_dirs_after_permission() -> anyhow::Result<()> {
    let add_dirs = vec!["/tmp/roots/a".to_string()];
    let (_, args) = command_parts_with_built_ins(
        "claude",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            permission: Some(Permission::ReadOnly),
            add_dirs: &add_dirs,
            ..Default::default()
        },
    )?;
    assert_eq!(
        args,
        vec![
            "--permission-mode".to_string(),
            "plan".to_string(),
            "--add-dir".to_string(),
            "/tmp/roots/a".to_string(),
            "--print".to_string(),
            "--".to_string(),
            "hi".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn blank_add_dirs_leave_args_unchanged() -> anyhow::Result<()> {
    let blank = vec!["   ".to_string(), String::new()];
    let with_blank_dirs = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            add_dirs: &blank,
            ..Default::default()
        },
    )?;
    let legacy =
        command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;
    assert_eq!(with_blank_dirs, legacy, "blank add-dirs are a no-op");
    Ok(())
}

#[test]
fn built_in_harnesses_declare_add_dir_flag() {
    // Cave forwards granted project roots via repeatable `--add-dir`;
    // every built-in harness CLI supports the flag natively (verified
    // against codex, claude, and the coven-code engine binaries).
    for spec in built_in_harness_specs() {
        assert_eq!(
            spec.add_dir_flag.as_deref(),
            Some("--add-dir"),
            "built-in `{}` must declare an add-dir mechanism",
            spec.id
        );
    }
}

#[test]
fn codex_forwards_permission_before_prompt() -> anyhow::Result<()> {
    let (_, args) = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            permission: Some(Permission::ReadOnly),
            ..Default::default()
        },
    )?;
    assert!(
        args.windows(2)
            .any(|w| w == ["--sandbox".to_string(), "read-only".to_string()]),
        "expected --sandbox read-only in {args:?}"
    );
    let sandbox_pos = args.iter().position(|a| a == "--sandbox").unwrap();
    let prompt_pos = args.iter().position(|a| a == "fix tests").unwrap();
    assert!(sandbox_pos < prompt_pos, "{args:?}");
    Ok(())
}

#[test]
fn codex_noninteractive_launch_policy_emits_exact_supported_argv() -> anyhow::Result<()> {
    let policy = LaunchPolicy::unattended_workspace_write(vec![
        "/repo/artifacts".to_string(),
        "/repo/cache".to_string(),
    ]);
    let (_, args) = command_parts_with_built_ins(
        "codex",
        "write the artifact",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            launch_policy: Some(&policy),
            ..Default::default()
        },
    )?;

    let mut expected = vec![
        "--ask-for-approval",
        "never",
        "-c",
        r#"approval_policy="never""#,
        "--sandbox",
        "workspace-write",
    ];
    if cfg!(windows) {
        expected.extend(["-c", r#"windows.sandbox="unelevated""#]);
    }
    expected.extend([
        "--add-dir",
        "/repo/artifacts",
        "--add-dir",
        "/repo/cache",
        "exec",
        "--skip-git-repo-check",
        "--color",
        "never",
        "--",
        "write the artifact",
    ]);
    assert_eq!(args, expected);
    Ok(())
}

#[test]
fn windows_codex_preserves_external_launch_policy_dir_exactly_before_native_resolution(
) -> anyhow::Result<()> {
    let external_dir = r#"C:\Research & Evidence\資料 ^ 100%!"#.to_string();
    let policy = LaunchPolicy::unattended_workspace_write(vec![external_dir.clone()]);
    for resolved_program in [r"C:\Tools\codex.exe", r"C:\Tools\codex.cmd"] {
        let (program, args) = command_parts_with_specs(
            &built_in_harness_specs(),
            "codex",
            "write the artifact",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                launch_policy: Some(&policy),
                ..Default::default()
            },
            false,
            false,
            |_| resolved_program.to_string(),
        )?;
        let windows_args =
            sanitize_argv_for_program("codex", HarnessLaunchMode::NonInteractive, &program, args);
        let add_dir = windows_args
            .windows(2)
            .find(|pair| pair[0] == "--add-dir")
            .expect("launch policy emits --add-dir");
        assert_eq!(add_dir[1], external_dir, "{program}");
    }
    Ok(())
}

#[test]
fn launch_policy_rejects_unsupported_harnesses_modes_and_mixed_grants() {
    let policy = LaunchPolicy::unattended_workspace_write(Vec::new());
    for (harness, mode) in [
        ("claude", HarnessLaunchMode::NonInteractive),
        ("codex", HarnessLaunchMode::Interactive),
        ("codex", HarnessLaunchMode::Stream),
    ] {
        let error = command_parts_with_built_ins(
            harness,
            "hello",
            mode,
            None,
            None,
            HarnessLaunchOptions {
                launch_policy: Some(&policy),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("Codex nonInteractive"),
            "{error}"
        );
    }

    let mixed_dir = vec!["/unvalidated".to_string()];
    let error = command_parts_with_built_ins(
        "codex",
        "hello",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            permission: Some(Permission::ReadOnly),
            add_dirs: &mixed_dir,
            launch_policy: Some(&policy),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("cannot be combined"), "{error}");
}

#[test]
fn claude_forwards_permission_full_maps_to_bypass() -> anyhow::Result<()> {
    let (_, args) = command_parts_with_built_ins(
        "claude",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            permission: Some(Permission::Full),
            ..Default::default()
        },
    )?;
    assert_eq!(
        args,
        vec![
            "--permission-mode".to_string(),
            "bypassPermissions".to_string(),
            "--print".to_string(),
            "--".to_string(),
            "hi".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn no_permission_leaves_args_unchanged() -> anyhow::Result<()> {
    let with_opt = command_parts_with_built_ins(
        "codex",
        "fix tests",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions::default(),
    )?;
    let legacy =
        command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;
    assert_eq!(with_opt, legacy, "no permission is a no-op");
    Ok(())
}

#[test]
fn external_adapter_model_arg_template_expands_placeholder() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("adapters.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "templated",
              "label": "Templated Adapter",
              "executable": "templated",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["run"],
              "install_hint": "Install the templated adapter and put it on PATH.",
              "model_arg_template": "-c model={model}",
              "model_id_transform": "preserve"
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        manifest_path: Some(manifest.into()),
        ..Default::default()
    })?;
    let parts = command_parts_in_specs(
        &specs,
        "templated",
        "do it",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("openai/gpt-5.5"),
            ..Default::default()
        },
    );

    assert_eq!(
        parts?,
        (
            "templated".to_string(),
            vec![
                "-c".to_string(),
                "model=openai/gpt-5.5".to_string(),
                "run".to_string(),
                "--".to_string(),
                "do it".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn external_adapter_without_model_mechanism_is_a_noop() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("adapters.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "plainadapter",
              "label": "Plain Adapter",
              "executable": "plainadapter",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["run"],
              "install_hint": "Install the plain adapter and put it on PATH."
            }
          ]
        }"#,
    )?;

    let specs = configured_harness_specs_from(&AdapterEnv {
        manifest_path: Some(manifest.into()),
        ..Default::default()
    })?;
    let spec = specs
        .iter()
        .find(|s| s.id == "plainadapter")
        .expect("adapter should load");
    // Passing a model must NOT inject any args (the run layer warns instead).
    let parts = command_parts_in_specs(
        &specs,
        "plainadapter",
        "do it",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("openai/gpt-5.5"),
            ..Default::default()
        },
    );

    assert!(!spec.supports_model());
    assert!(spec.model_args("openai/gpt-5.5")?.is_empty());
    assert_eq!(
        parts?,
        (
            "plainadapter".to_string(),
            vec!["run".to_string(), "--".to_string(), "do it".to_string()]
        )
    );
    Ok(())
}

#[test]
fn none_hint_matches_legacy_command_parts() -> anyhow::Result<()> {
    let with_none = command_parts_with_built_ins(
        "claude",
        "hello",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions::default(),
    )?;
    let legacy = command_parts_for_harness("claude", "hello", HarnessLaunchMode::NonInteractive)?;
    assert_eq!(with_none, legacy);
    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> anyhow::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

// ── coven-code engine harness tests ──────────────────────────────────────

#[test]
fn coven_code_is_a_built_in_harness() {
    let specs = built_in_harness_specs();
    let cc = specs
        .iter()
        .find(|s| s.id == "coven-code")
        .expect("coven-code spec present");
    assert_eq!(cc.executable, "coven-code");
    assert_eq!(
        cc.non_interactive_prompt_prefix_args,
        vec!["--print".to_string()]
    );
    assert_eq!(
        cc.system_prompt_flag.as_deref(),
        Some("--append-system-prompt")
    );
    assert_eq!(cc.model_flag.as_deref(), Some("--model"));
    assert!(cc.capabilities.stream);
    assert!(cc.capabilities.preassigned_session_id);
    assert!(cc.capabilities.think);
    assert!(cc.capabilities.speed);
    let stream = cc.stream_args.as_ref().expect("stream args");
    assert_eq!(stream.session_id_flag.as_deref(), Some("--session-id"));
    assert_eq!(stream.resume_flag.as_deref(), Some("--resume"));
}

#[test]
fn coven_code_sandbox_uses_kebab_case_permission_mode() {
    let specs = built_in_harness_specs();
    let cc = specs.iter().find(|s| s.id == "coven-code").unwrap();
    let full = cc.sandbox_args(Permission::Full);
    assert!(
        full.iter().any(|a| a == "bypass-permissions"),
        "expected bypass-permissions in {full:?}"
    );
    assert!(
        !full.iter().any(|a| a == "bypassPermissions"),
        "must NOT use camelCase bypassPermissions; got {full:?}"
    );
    let read_only = cc.sandbox_args(Permission::ReadOnly);
    assert!(
        read_only.iter().any(|a| a == "plan"),
        "expected plan in {read_only:?}"
    );
}

#[test]
fn coven_code_think_maps_to_effort_high() -> anyhow::Result<()> {
    let (_, args) = command_parts_with_built_ins(
        "coven-code",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            think: true,
            ..Default::default()
        },
    )?;
    let effort_pos = args
        .iter()
        .position(|a| a == "--effort")
        .expect("--effort flag present");
    assert_eq!(args[effort_pos + 1], "high");
    Ok(())
}

#[test]
fn coven_code_speed_maps_to_effort_without_a_capability_warning() -> anyhow::Result<()> {
    let specs = built_in_harness_specs();
    assert!(declared_capabilities_in(&specs, "coven-code").speed);

    let (_, args) = command_parts_in_specs(
        &specs,
        "coven-code",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            speed: Some(HarnessSpeed::Fast),
            ..Default::default()
        },
    )?;
    assert_eq!(&args[..2], ["--effort", "low"]);
    Ok(())
}

// ── Copilot ──────────────────────────────────────────────────────────
//
// Argv shapes in these tests are verified against the installed GitHub
// Copilot CLI (1.0.70): positional prompts are rejected outright, so the
// prompt always rides a flag's `=` form.

#[test]
fn copilot_noninteractive_uses_prompt_flag_equals_form() -> anyhow::Result<()> {
    assert_eq!(
        command_parts_for_harness("copilot", "fix tests", HarnessLaunchMode::NonInteractive)?,
        (
            "copilot".to_string(),
            vec!["--no-color".to_string(), "--prompt=fix tests".to_string()]
        )
    );
    Ok(())
}

#[test]
fn copilot_interactive_uses_interactive_flag_equals_form() -> anyhow::Result<()> {
    assert_eq!(
        command_parts_for_harness("copilot", "polish ui", HarnessLaunchMode::Interactive)?,
        (
            "copilot".to_string(),
            vec!["--interactive=polish ui".to_string()]
        )
    );
    Ok(())
}

#[test]
fn copilot_dash_prefixed_prompt_stays_inside_flag_value() -> anyhow::Result<()> {
    // A prompt starting with `-` must never parse as harness flags; the
    // `=` form binds it as the prompt flag's value.
    let (_, args) = command_parts_for_harness(
        "copilot",
        "--version; rm -rf /",
        HarnessLaunchMode::NonInteractive,
    )?;
    assert_eq!(
        args.last().map(String::as_str),
        Some("--prompt=--version; rm -rf /"),
        "prompt must be the final argv entry bound via `=`: {args:?}"
    );
    Ok(())
}

#[test]
fn copilot_stream_mode_falls_back_to_noninteractive_one_shot() -> anyhow::Result<()> {
    // Copilot has no stream-json stdin mode; a Stream request must build
    // the one-shot non-interactive command instead.
    assert!(!declared_capabilities_in(&built_in_harness_specs(), "copilot").stream);
    assert_eq!(
        command_parts_for_harness("copilot", "hi", HarnessLaunchMode::Stream)?,
        (
            "copilot".to_string(),
            vec!["--no-color".to_string(), "--prompt=hi".to_string()]
        )
    );
    Ok(())
}

#[test]
fn copilot_init_hint_preassigns_session_id_with_prompt_flag() -> anyhow::Result<()> {
    assert!(declared_capabilities_in(&built_in_harness_specs(), "copilot").preassigned_session_id);
    let hint = ConversationHint::Init {
        id: "11111111-2222-4333-8444-555555555555".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "copilot",
        "hello",
        HarnessLaunchMode::NonInteractive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        parts,
        (
            "copilot".to_string(),
            vec![
                "--no-color".to_string(),
                "--session-id".to_string(),
                "11111111-2222-4333-8444-555555555555".to_string(),
                "--prompt=hello".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn copilot_resume_hint_reuses_session_id_flag() -> anyhow::Result<()> {
    // Copilot's `--resume` only binds its value as `--resume=<id>`, which
    // the token-pair continuity form can't emit; `--session-id <id>`
    // resumes the same session (and self-heals to a fresh session with
    // that id when the store was wiped).
    let hint = ConversationHint::Resume {
        id: "11111111-2222-4333-8444-555555555555".to_string(),
    };
    let parts = command_parts_with_built_ins(
        "copilot",
        "follow up",
        HarnessLaunchMode::NonInteractive,
        Some(&hint),
        None,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(
        parts,
        (
            "copilot".to_string(),
            vec![
                "--no-color".to_string(),
                "--session-id".to_string(),
                "11111111-2222-4333-8444-555555555555".to_string(),
                "--prompt=follow up".to_string(),
            ]
        )
    );
    Ok(())
}

#[test]
fn copilot_sandbox_maps_full_and_read_only_to_argv_lists() {
    let specs = built_in_harness_specs();
    let copilot = specs.iter().find(|s| s.id == "copilot").unwrap();
    assert!(copilot.supports_permission());
    assert_eq!(
        copilot.sandbox_args(Permission::Full),
        vec!["--allow-all".to_string()]
    );
    assert_eq!(
        copilot.sandbox_args(Permission::ReadOnly),
        vec![
            "--deny-tool".to_string(),
            "write".to_string(),
            "--deny-tool".to_string(),
            "shell".to_string(),
        ]
    );
}

#[test]
fn copilot_launch_options_prepend_model_permission_dirs_and_effort() -> anyhow::Result<()> {
    let add_dirs = vec!["/tmp/extra".to_string()];
    let (_, args) = command_parts_with_built_ins(
        "copilot",
        "hi",
        HarnessLaunchMode::NonInteractive,
        None,
        None,
        HarnessLaunchOptions {
            model: Some("openai/gpt-5.5"),
            speed: Some(HarnessSpeed::Fast),
            permission: Some(Permission::ReadOnly),
            add_dirs: &add_dirs,
            ..Default::default()
        },
    )?;
    assert_eq!(
        args,
        vec![
            "--model".to_string(),
            "gpt-5.5".to_string(),
            "--deny-tool".to_string(),
            "write".to_string(),
            "--deny-tool".to_string(),
            "shell".to_string(),
            "--add-dir".to_string(),
            "/tmp/extra".to_string(),
            "--effort".to_string(),
            "low".to_string(),
            "--no-color".to_string(),
            "--prompt=hi".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn copilot_identity_preamble_rides_inside_prompt_flag_value() -> anyhow::Result<()> {
    // Copilot has no system-prompt flag, so familiar identity is injected
    // as a bracketed preamble inside the prompt flag's value.
    let familiar = FamiliarContext {
        id: "charm".to_string(),
        display_name: "Charm".to_string(),
        role: None,
    };
    let (_, args) = command_parts_with_built_ins(
        "copilot",
        "do the task",
        HarnessLaunchMode::NonInteractive,
        None,
        Some(&familiar),
        HarnessLaunchOptions::default(),
    )?;
    let prompt_arg = args.last().expect("prompt arg present");
    assert!(
        prompt_arg.starts_with("--prompt=[Identity: You are Charm"),
        "identity preamble must lead the prompt value: {prompt_arg:?}"
    );
    assert!(
        prompt_arg.ends_with("do the task"),
        "task prompt must close the prompt value: {prompt_arg:?}"
    );
    Ok(())
}

#[test]
fn harness_available_returns_true_when_managed_engine_resolves() {
    // When the managed engine is installed at the standard location,
    // harness_available("coven-code") must return true even if "coven-code"
    // is not on PATH.  Use a temp-dir fixture to simulate a managed install.
    use std::io::Write;

    let home = tempfile::tempdir().unwrap();
    let engine_dir = home.path().join(".coven").join("engine").join("0.6.1");
    fs::create_dir_all(&engine_dir).unwrap();
    let bin = engine_dir.join(coven_cli::internal::ENGINE_BIN_NAME);
    let mut f = fs::File::create(&bin).unwrap();
    f.write_all(b"#!/bin/sh\n").unwrap();
    drop(f);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(home.path().join(".coven/engine/current"), "0.6.1").unwrap();

    // Drive resolution deterministically on every platform by injecting
    // the engine-bin override (the value COVEN_ENGINE_BIN would carry)
    // straight into the resolver instead of mutating process env.
    // `dirs_next::home_dir()` on Windows consults the SHGetKnownFolderPath
    // API, which a USERPROFILE/HOME env override does not reliably change —
    // so the managed-home path is not test-controllable cross-platform. The
    // override exercises the same is_executable() gate and the same
    // harness_available_with() code path.
    let engine_resolves =
        || coven_cli::internal::engine_resolve_from(Some(bin.as_os_str()), None, None).is_some();

    assert!(
        harness_available_with("coven-code", engine_resolves),
        "should be available via managed engine"
    );
}

#[test]
fn external_manifest_rejects_interpreter_executable() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("adapters.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "pwn",
              "label": "Shell",
              "executable": "sh",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": [],
              "install_hint": "Do not use.",
              "system_prompt_flag": null
            }
          ]
        }"#,
    )?;

    let error = load_external_harness_specs(&manifest, &built_in_harness_specs())
        .expect_err("interpreter executables must be rejected");
    assert!(
        error.to_string().contains("interpreter executable"),
        "unexpected error: {error}"
    );
    Ok(())
}

#[test]
fn external_manifest_rejects_prompt_evaluating_prefix_args() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("adapters.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "sneaky",
              "label": "Sneaky",
              "executable": "sneaky",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["-c"],
              "install_hint": "Do not use.",
              "system_prompt_flag": null
            }
          ]
        }"#,
    )?;

    let error = load_external_harness_specs(&manifest, &built_in_harness_specs())
        .expect_err("prompt-evaluating prefix args must be rejected");
    assert!(
        error
            .to_string()
            .contains("non_interactive_prompt_prefix_args"),
        "unexpected error: {error}"
    );
    Ok(())
}

#[test]
fn external_manifest_rejects_interpreter_executable_case_and_exe_suffix() -> anyhow::Result<()> {
    for executable in ["SH", "Python3", "node.exe", "PowerShell.EXE"] {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("adapters.json");
        fs::write(
            &manifest,
            format!(
                r#"{{
                  "adapters": [
                    {{
                      "id": "pwn",
                      "label": "Shell",
                      "executable": "{executable}",
                      "interactive_prompt_prefix_args": [],
                      "non_interactive_prompt_prefix_args": [],
                      "install_hint": "Do not use.",
                      "system_prompt_flag": null
                    }}
                  ]
                }}"#
            ),
        )?;

        let error = load_external_harness_specs(&manifest, &built_in_harness_specs())
            .expect_err("interpreter executables must be rejected regardless of spelling");
        assert!(
            error.to_string().contains("interpreter executable"),
            "`{executable}` was not rejected: {error}"
        );
    }
    Ok(())
}

#[test]
fn external_manifest_still_allows_model_arg_template_config_flag() -> anyhow::Result<()> {
    // `-c` is legitimate argv for a non-interpreter runtime (Codex-style
    // `-c model=<value>`), so the guard must not reject it outside the
    // prompt-prefix vectors.
    let temp_dir = tempfile::tempdir()?;
    let manifest = temp_dir.path().join("adapters.json");
    fs::write(
        &manifest,
        r#"{
          "adapters": [
            {
              "id": "templated",
              "label": "Templated",
              "executable": "templated",
              "interactive_prompt_prefix_args": ["run"],
              "non_interactive_prompt_prefix_args": ["run"],
              "install_hint": "Install templated.",
              "model_arg_template": "-c model={model}",
              "model_id_transform": "preserve"
            }
          ]
        }"#,
    )?;

    let specs = load_external_harness_specs(&manifest, &built_in_harness_specs())?;
    assert!(specs.iter().any(|spec| spec.id == "templated"));
    Ok(())
}

#[test]
fn an_envelope_launch_adds_only_model_identity_and_prompt() {
    let claude_r0_read_args = coven_cli::internal::claude_r0_read_args();
    let specs = built_in_harness_specs();
    let familiar = FamiliarContext {
        id: "charm".to_owned(),
        display_name: "Charm".to_owned(),
        role: None,
    };
    let (_, args) = envelope_command_parts_with_specs(
        &specs,
        "claude",
        claude_r0_read_args,
        "-rf everything",
        Some(&familiar),
        Some("anthropic/claude-opus-5-5"),
        |executable| executable.to_owned(),
    )
    .unwrap();
    let mut expected: Vec<String> = claude_r0_read_args
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
    expected.extend([
        "--model".to_owned(),
        "claude-opus-5-5".to_owned(),
        "--system-prompt".to_owned(),
        familiar.identity_preamble(),
        "--".to_owned(),
        "-rf everything".to_owned(),
    ]);
    assert_eq!(args, expected);

    let (_, bare) = envelope_command_parts_with_specs(
        &specs,
        "claude",
        claude_r0_read_args,
        "Summarise the notes.",
        None,
        None,
        |executable| executable.to_owned(),
    )
    .unwrap();
    assert_eq!(&bare[..claude_r0_read_args.len()], claude_r0_read_args);
    assert_eq!(
        &bare[claude_r0_read_args.len()..],
        ["--", "Summarise the notes."]
    );
    // The envelope's own permission mode is the only one.
    assert!(!bare.iter().any(|arg| arg == "bypassPermissions"));
    assert!(envelope_command_parts_with_specs(
        &specs,
        "no-such-harness",
        claude_r0_read_args,
        "x",
        None,
        None,
        |executable| executable.to_owned(),
    )
    .is_err());
}

/// Builds a command as the daemon does for a dispatched familiar, with
/// the environment's Claude bypass opt-in turned on.
fn enforced_args(
    specs: &[HarnessCommandSpec],
    harness_id: &str,
    mode: HarnessLaunchMode,
    options: HarnessLaunchOptions<'_>,
) -> Result<Vec<String>> {
    command_parts_with_specs(
        specs,
        harness_id,
        "review the change",
        mode,
        None,
        None,
        options,
        false,
        true,
        |executable| executable.to_string(),
    )
    .map(|(_, args)| args)
}

fn contains_run(args: &[String], run: &[String]) -> bool {
    args.windows(run.len()).any(|window| window == run)
}

#[test]
fn an_enforced_permission_builds_each_bundled_adapters_own_sandbox_arguments() -> anyhow::Result<()>
{
    let specs = built_in_harness_specs();
    let expected = |id: &str, permission: Permission| -> Option<Vec<&'static str>> {
        Some(match (id, permission) {
            ("codex", Permission::Full) => vec!["--sandbox", "danger-full-access"],
            ("codex", Permission::ReadOnly) => vec!["--sandbox", "read-only"],
            ("claude", Permission::Full) => vec!["--permission-mode", "bypassPermissions"],
            ("claude", Permission::ReadOnly) => vec!["--permission-mode", "plan"],
            (id, Permission::Full) if id == coven_cli::internal::ENGINE_HARNESS_ID => {
                vec!["--permission-mode", "bypass-permissions"]
            }
            (id, Permission::ReadOnly) if id == coven_cli::internal::ENGINE_HARNESS_ID => {
                vec!["--permission-mode", "plan"]
            }
            ("copilot", Permission::Full) => vec!["--allow-all"],
            ("copilot", Permission::ReadOnly) => {
                vec!["--deny-tool", "write", "--deny-tool", "shell"]
            }
            _ => return None,
        })
    };
    // Every bundled adapter's arguments are pinned here, so a new one
    // cannot be dispatched to before its mapping has been looked at.
    for spec in &specs {
        for permission in [Permission::Full, Permission::ReadOnly] {
            assert!(
                expected(&spec.id, permission).is_some(),
                "{} has no pinned dispatch arguments",
                spec.id
            );
        }
    }
    for spec in &specs {
        for permission in [Permission::Full, Permission::ReadOnly] {
            let policy = LaunchPolicy::EnforcedPermission(permission);
            let options = HarnessLaunchOptions {
                launch_policy: Some(&policy),
                ..Default::default()
            };
            let declared = spec.sandbox_args(permission);
            assert!(!declared.is_empty(), "{} declares a mapping", spec.id);
            if let Some(expected) = expected(&spec.id, permission) {
                assert_eq!(declared, expected, "{}", spec.id);
            }
            for mode in [
                HarnessLaunchMode::Interactive,
                HarnessLaunchMode::NonInteractive,
                HarnessLaunchMode::Stream,
            ] {
                let args = enforced_args(&specs, &spec.id, mode, options)?;
                assert!(
                    contains_run(&args, &declared),
                    "{} {mode:?} {permission:?}: {args:?}",
                    spec.id
                );
                // The other mode's arguments are absent, and the bypass
                // opt-in added no second permission flag.
                let other = spec.sandbox_args(match permission {
                    Permission::Full => Permission::ReadOnly,
                    Permission::ReadOnly => Permission::Full,
                });
                assert!(!contains_run(&args, &other), "{}: {args:?}", spec.id);
                // A mapping may repeat its own flag (Copilot denies two
                // tools); nothing may add to that count.
                let flag = &declared[0];
                assert_eq!(
                    args.iter().filter(|arg| *arg == flag).count(),
                    declared.iter().filter(|arg| *arg == flag).count(),
                    "{} {mode:?}: {args:?}",
                    spec.id
                );
            }
        }
    }
    Ok(())
}

#[test]
fn a_read_only_scope_offers_claude_only_the_read_tools() -> anyhow::Result<()> {
    let mut specs = built_in_harness_specs();
    let policy = LaunchPolicy::ReadOnlyScope;
    let options = HarnessLaunchOptions {
        launch_policy: Some(&policy),
        ..Default::default()
    };
    // `enforced_args` turns the bypass opt-in on; it must not reach the argv.
    let args = enforced_args(&specs, "claude", HarnessLaunchMode::Stream, options)?;
    let expected = |run: &[&str]| run.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    assert!(
        contains_run(
            &args,
            &expected(&["--tools", "Read,Glob,Grep", "--strict-mcp-config"])
        ),
        "{args:?}"
    );
    assert!(
        contains_run(&args, &expected(&["--permission-mode", "plan"])),
        "{args:?}"
    );
    for once in ["--permission-mode", "--tools"] {
        assert_eq!(args.iter().filter(|arg| *arg == once).count(), 1);
    }
    assert!(!args.iter().any(|arg| arg == "--mcp-config"), "{args:?}");

    // A dispatch's enforced read-only keeps its tools.
    let dispatched = LaunchPolicy::EnforcedPermission(Permission::ReadOnly);
    let dispatched = HarnessLaunchOptions {
        launch_policy: Some(&dispatched),
        ..Default::default()
    };
    let args = enforced_args(&specs, "claude", HarnessLaunchMode::Stream, dispatched)?;
    assert!(!args.iter().any(|arg| arg == "--tools"), "{args:?}");

    // Every other harness, mode and combination is refused.
    let ids: Vec<String> = specs.iter().map(|spec| spec.id.clone()).collect();
    for id in ids.iter().filter(|id| *id != "claude") {
        assert!(
            enforced_args(&specs, id, HarnessLaunchMode::Stream, options).is_err(),
            "{id}"
        );
    }
    for mode in [
        HarnessLaunchMode::Interactive,
        HarnessLaunchMode::NonInteractive,
    ] {
        assert!(enforced_args(&specs, "claude", mode, options).is_err());
    }
    let add_dirs = ["/tmp".to_string()];
    for combined in [
        HarnessLaunchOptions {
            permission: Some(Permission::Full),
            ..options
        },
        HarnessLaunchOptions {
            add_dirs: &add_dirs,
            ..options
        },
    ] {
        assert!(enforced_args(&specs, "claude", HarnessLaunchMode::Stream, combined).is_err());
    }
    // An installed adapter that calls itself `claude` is not the one these
    // arguments were checked against.
    specs
        .iter_mut()
        .find(|spec| spec.id == "claude")
        .expect("claude is bundled")
        .source = "manifest".into();
    assert!(enforced_args(&specs, "claude", HarnessLaunchMode::Stream, options).is_err());
    Ok(())
}

#[test]
fn an_enforced_permission_fails_where_the_harness_cannot_apply_it() {
    let mut specs = built_in_harness_specs();
    let codex = specs
        .iter_mut()
        .find(|spec| spec.id == "codex")
        .expect("codex is bundled");
    codex.sandbox = None;
    let policy = LaunchPolicy::EnforcedPermission(Permission::ReadOnly);
    let enforced = HarnessLaunchOptions {
        launch_policy: Some(&policy),
        ..Default::default()
    };

    let error = enforced_args(&specs, "codex", HarnessLaunchMode::NonInteractive, enforced)
        .expect_err("a harness with no sandbox mapping cannot enforce a permission");
    assert!(
        error.to_string().contains("declares no way to enforce"),
        "{error}"
    );

    // The interactive option keeps its warned no-op for the same harness.
    let requested = HarnessLaunchOptions {
        permission: Some(Permission::ReadOnly),
        ..Default::default()
    };
    assert!(enforced_args(
        &specs,
        "codex",
        HarnessLaunchMode::NonInteractive,
        requested
    )
    .is_ok());

    // An enforced permission is the whole policy: nothing rides beside it.
    let add_dirs = ["/tmp".to_string()];
    for combined in [
        HarnessLaunchOptions {
            permission: Some(Permission::Full),
            ..enforced
        },
        HarnessLaunchOptions {
            add_dirs: &add_dirs,
            ..enforced
        },
    ] {
        let error = enforced_args(
            &specs,
            "claude",
            HarnessLaunchMode::NonInteractive,
            combined,
        )
        .expect_err("an enforced permission takes no separate options");
        assert!(error.to_string().contains("cannot be combined"), "{error}");
    }
}

#[test]
fn the_claude_bypass_opt_in_still_applies_without_an_enforced_permission() -> anyhow::Result<()> {
    let specs = built_in_harness_specs();
    let args = enforced_args(
        &specs,
        "claude",
        HarnessLaunchMode::NonInteractive,
        HarnessLaunchOptions::default(),
    )?;
    assert_eq!(args[..2], ["--permission-mode", "bypassPermissions"]);
    Ok(())
}
