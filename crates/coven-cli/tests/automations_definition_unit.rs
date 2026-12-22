use coven_cli::internal::definition::*;
use serde_json::json;
use serde_json::Value;

fn valid_definition() -> Value {
    json!({
        "schemaVersion": 1,
        "id": "daily-notes",
        "name": "Daily notes",
        "status": "PAUSED",
        "rrule": "FREQ=DAILY;BYHOUR=9",
        "timezone": "local",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "familiarId": "charm",
        "prompt": "Write the daily reflection."
    })
}

#[test]
fn parses_and_validates_a_complete_definition() {
    let definition = RoutineDefinition::from_json(&valid_definition()).unwrap();
    assert_eq!(definition.id, "daily-notes");
    assert_eq!(definition.status, RoutineStatus::Paused);
    assert_eq!(definition.timezone, RoutineTimezone::Local);
    assert_eq!(definition.timeout_minutes, 30);
}

#[test]
fn accepts_a_valid_iana_timezone() {
    let mut value = valid_definition();
    value
        .as_object_mut()
        .unwrap()
        .insert("timezone".to_string(), json!("America/New_York"));

    let definition = RoutineDefinition::from_json(&value).unwrap();

    assert_eq!(
        serde_json::to_value(definition).unwrap()["timezone"],
        "America/New_York"
    );
}

#[test]
fn durable_name_validation_and_definition_round_trips_agree() {
    use coven_cli::internal::contract::types::Timezone;
    for name in [
        "utc",
        "UTC",
        "Etc/UTC",
        "US/Eastern",
        "Canada/Pacific",
        "EST5EDT",
    ] {
        let zone: RoutineTimezone = serde_json::from_value(json!(name)).unwrap();
        assert_eq!(serde_json::to_value(&zone).unwrap(), json!(name));
        assert_eq!(Timezone::new(name.into()).unwrap().as_str(), name);
        assert_eq!(
            RoutineTimezone::Local
                .resolve_local_with(|| Ok(name.into()))
                .unwrap(),
            zone
        );
    }
    for name in [
        "uTc",
        "europe/berlin",
        "AMERICA/VANCOUVER",
        "Factory",
        "Z",
        "+02:00",
        "UTC ",
        "",
    ] {
        assert!(
            serde_json::from_value::<RoutineTimezone>(json!(name)).is_err(),
            "{name}"
        );
        assert!(Timezone::new(name.into()).is_err(), "{name}");
        assert!(RoutineTimezone::Local
            .resolve_local_with(|| Ok(name.into()))
            .is_err());
    }
    assert!(Timezone::new("local".into()).is_err());
    assert!(RoutineTimezone::Local
        .resolve_local_with(|| Ok("local".into()))
        .is_err());
}

#[test]
fn rejects_an_unknown_iana_timezone() {
    let mut value = valid_definition();
    value
        .as_object_mut()
        .unwrap()
        .insert("timezone".to_string(), json!("Mars/Olympus"));

    let error = RoutineDefinition::from_json(&value).unwrap_err();

    assert!(error.contains("valid IANA timezone"), "{error}");
}

#[test]
fn accepts_a_bounded_retry_policy() {
    let mut value = valid_definition();
    value.as_object_mut().unwrap().insert(
        "retry".to_string(),
        json!({
            "maxAttempts": 3,
            "backoffPolicy": "exponential",
            "backoffSeconds": 5,
            "retryableClasses": ["runtime_unavailable"]
        }),
    );

    let definition = RoutineDefinition::from_json(&value).unwrap();
    let serialized = serde_json::to_value(definition).unwrap();

    assert_eq!(serialized["retry"]["maxAttempts"], 3);
    assert_eq!(serialized["retry"]["backoffPolicy"], "exponential");
    assert_eq!(
        serialized["retry"]["retryableClasses"],
        json!(["runtime_unavailable"])
    );
}

#[test]
fn local_resolution_fails_explicitly_when_the_platform_cannot_prove_a_zone() {
    let error = RoutineTimezone::Local
        .resolve_local_with(|| Err("platform did not provide a TZID".to_string()))
        .unwrap_err();

    assert_eq!(error, "platform did not provide a TZID");
}

#[cfg(unix)]
#[test]
fn local_resolution_rejects_an_unrepresentable_tz_override() {
    const CHILD_ENV: &str = "COVEN_TEST_LOCAL_TIMEZONE_CHILD";
    const TEST_NAME: &str = "local_resolution_rejects_an_unrepresentable_tz_override";

    if std::env::var_os(CHILD_ENV).is_some() {
        let error = RoutineTimezone::Local
            .resolve_for_persistence()
            .unwrap_err();
        assert!(error.contains("TZ"), "{error}");
        return;
    }

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(CHILD_ENV, "1")
        .env("TZ", ":/tmp/coven-custom-zoneinfo")
        .status()
        .unwrap();

    assert!(status.success(), "child timezone assertion failed");
}

#[cfg(unix)]
#[test]
fn local_resolution_prefers_an_iana_tz_override() {
    const CHILD_ENV: &str = "COVEN_TEST_IANA_TIMEZONE_CHILD";
    const TEST_NAME: &str = "local_resolution_prefers_an_iana_tz_override";

    if std::env::var_os(CHILD_ENV).is_some() {
        let timezone = RoutineTimezone::Local.resolve_for_persistence().unwrap();
        assert_eq!(timezone.as_str(), "Pacific/Kiritimati");
        return;
    }

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(CHILD_ENV, "1")
        .env("TZ", "Pacific/Kiritimati")
        .status()
        .unwrap();

    assert!(status.success(), "child timezone assertion failed");
}

#[test]
fn rejects_a_missing_prompt() {
    let mut value = valid_definition();
    value.as_object_mut().unwrap().remove("prompt");
    let error = RoutineDefinition::from_json(&value).unwrap_err();
    assert!(error.contains("failed validation"), "{error}");
}

#[test]
fn rejects_a_bad_identifier() {
    let mut value = valid_definition();
    value
        .as_object_mut()
        .unwrap()
        .insert("id".to_string(), json!("daily notes!"));
    let error = RoutineDefinition::from_json(&value).unwrap_err();
    assert!(error.contains("id may contain only"), "{error}");
}

#[test]
fn rejects_an_unsupported_rrule() {
    let mut value = valid_definition();
    value
        .as_object_mut()
        .unwrap()
        .insert("rrule".to_string(), json!("FREQ=HOURLY"));
    let error = RoutineDefinition::from_json(&value).unwrap_err();
    assert!(error.contains("rrule"), "{error}");
}

#[test]
fn rejects_zero_timeout() {
    let mut value = valid_definition();
    value
        .as_object_mut()
        .unwrap()
        .insert("timeoutMinutes".to_string(), json!(0));
    let error = RoutineDefinition::from_json(&value).unwrap_err();
    assert!(error.contains("timeoutMinutes"), "{error}");
}

#[test]
fn rejects_output_target_until_atomic_delivery_is_certified() {
    for target in [
        json!("result.md"),
        json!({"kind": "file", "path": "~/private/notes.md"}),
        json!({"kind": "main-session", "scope": "familiar:cody:main"}),
        json!({"kind": "Main-Session"}),
        json!({"private": "value"}),
        json!(7),
    ] {
        let mut value = valid_definition();
        value["outputTarget"] = target.clone();
        let error = RoutineDefinition::from_json(&value).unwrap_err();
        assert!(
            error.contains("outputTarget is not supported"),
            "{target}: {error}"
        );
        assert!(
            !error.contains("private"),
            "the refused value is not echoed: {error}"
        );
    }
}

#[test]
fn accepts_the_certified_main_session_target() {
    let mut value = valid_definition();
    value["outputTarget"] = json!({"kind": "main-session"});
    let definition = RoutineDefinition::from_json(&value).unwrap();
    assert_eq!(
        definition.output_target,
        Some(OutputTarget::Certified(CertifiedOutputTarget {
            kind: OutputTargetKind::MainSession
        }))
    );
    assert_eq!(
        serde_json::to_value(&definition).unwrap()["outputTarget"],
        json!({"kind": "main-session"})
    );
    // An explicit null is no target, so stored legacy JSON keeps parsing.
    value["outputTarget"] = Value::Null;
    assert_eq!(
        RoutineDefinition::from_json(&value).unwrap().output_target,
        None
    );
}

/// The bar is enforced, not just written: every certified target names a
/// proof for every criterion, and every named proof is a real test.
#[test]
fn every_certified_target_proves_every_delivery_criterion() {
    // A Windows checkout may carry CRLF line endings.
    let proofs = include_str!("../src/automations/delivery.rs").replace("\r\n", "\n");
    assert!(!CERTIFIED_OUTPUT_TARGETS.is_empty());
    for certification in CERTIFIED_OUTPUT_TARGETS {
        for criterion in DeliveryCriterion::ALL {
            assert!(!criterion.requirement().is_empty());
            assert!(
                certification
                    .proofs
                    .iter()
                    .any(|(proved, _)| *proved == criterion),
                "{:?} has no proof for {criterion:?}",
                certification.kind
            );
        }
        for (criterion, test) in certification.proofs {
            assert!(
                proofs.contains(&format!("#[test]\n    fn {test}()")),
                "{criterion:?} names `{test}`, which is not a test in delivery.rs"
            );
        }
    }
}

#[test]
fn legacy_parser_ignores_unknown_fields_while_v1_parser_rejects_them() {
    let mut value = valid_definition();
    value
        .as_object_mut()
        .unwrap()
        .insert("futureField".to_string(), json!("ignored by legacy"));

    assert!(RoutineDefinition::from_legacy_json(&value).is_ok());
    let error = RoutineDefinition::from_json(&value).unwrap_err();
    assert!(error.contains("unknown field `futureField`"), "{error}");
}

fn with_authority(authority: Value) -> Value {
    let mut value = valid_definition();
    value["authority"] = authority;
    value
}

fn r0_authority() -> Value {
    json!({
        "actionType": "analysis.read",
        "riskClass": "R0",
        "capabilities": ["analysis.read"],
        "scopes": [{
            "kind": "filesystem",
            "root": "workspace",
            "path": "notes",
            "access": "read",
            "recursive": true
        }],
        "proposalSafe": true
    })
}

#[test]
fn a_declared_authority_is_admitted_and_round_trips() {
    let declared = RoutineDefinition::from_json(&with_authority(r0_authority())).unwrap();
    assert_eq!(
        serde_json::to_value(&declared).unwrap()["authority"],
        r0_authority()
    );
    // A definition that declares nothing serializes as before, so existing
    // definition digests do not move.
    let plain = RoutineDefinition::from_json(&valid_definition()).unwrap();
    assert_eq!(plain.authority, None);
    assert!(serde_json::to_value(&plain)
        .unwrap()
        .get("authority")
        .is_none());
}

#[test]
fn a_malformed_authority_is_refused_for_what_is_wrong() {
    let edit = |change: &dyn Fn(&mut Value)| {
        let mut authority = r0_authority();
        change(&mut authority);
        RoutineDefinition::from_json(&with_authority(authority)).unwrap_err()
    };
    for (error, expected) in [
        (
            edit(&|a| a["actionType"] = json!("Analysis Read")),
            "authority.actionType",
        ),
        (
            edit(&|a| a["capabilities"] = json!([])),
            "authority.capabilities",
        ),
        (
            edit(&|a| a["capabilities"] = json!(["analysis.read", "analysis.read"])),
            "authority.capabilities",
        ),
        (
            edit(&|a| a["scopes"] = json!(["notes"])),
            "authority.scopes",
        ),
        (edit(&|a| a["riskClass"] = json!("R5")), "unknown variant"),
        (edit(&|a| a["grant"] = json!(true)), "unknown field"),
        (
            edit(&|a| {
                a.as_object_mut().unwrap().remove("proposalSafe");
            }),
            "missing field",
        ),
    ] {
        assert!(error.contains(expected), "{expected}: {error}");
    }
}

fn with_postcondition(mut value: Value) -> Value {
    value["cwd"] = json!("/work/echo");
    value["postcondition"] = json!({
        "kind": "file",
        "path": "{cwd}/memory/dreaming/days/{localYesterday}.md",
        "mustMatchLines": ["^generatedAt: *\\S"],
        "modifiedDuringRun": true,
        "acceptLeftAsWritten": true
    });
    value
}

#[test]
fn a_declared_postcondition_is_kept_through_validation_and_serialization() {
    let definition = RoutineDefinition::from_json(&with_postcondition(valid_definition()))
        .expect("a valid postcondition");
    let postcondition = definition.postcondition.as_ref().unwrap();
    assert!(postcondition.modified_during_run);
    let serialized = serde_json::to_value(&definition).unwrap();
    assert_eq!(
        serialized["postcondition"],
        with_postcondition(valid_definition())["postcondition"]
    );
    // A routine without one serializes exactly as before.
    let plain = RoutineDefinition::from_json(&valid_definition()).unwrap();
    assert!(serde_json::to_value(plain)
        .unwrap()
        .get("postcondition")
        .is_none());
}

#[test]
fn a_postcondition_is_validated_against_the_routine() {
    let mut no_cwd = with_postcondition(valid_definition());
    no_cwd.as_object_mut().unwrap().remove("cwd");
    let error = RoutineDefinition::from_json(&no_cwd).unwrap_err();
    assert!(
        error.contains("uses {cwd} but the routine has no cwd"),
        "{error}"
    );

    let mut under_authority = with_postcondition(valid_definition());
    under_authority["authority"] = r0_authority();
    let error = RoutineDefinition::from_json(&under_authority).unwrap_err();
    assert!(
        error.contains("postcondition is not supported on a routine that declares authority"),
        "{error}"
    );
}

#[test]
fn the_legacy_api_refuses_rather_than_drops_a_postcondition() {
    let error =
        RoutineDefinition::from_legacy_json(&with_postcondition(valid_definition())).unwrap_err();
    assert!(
        error.contains("postcondition can only be declared through the versioned definition API"),
        "{error}"
    );
    let mut null = valid_definition();
    null["postcondition"] = Value::Null;
    assert!(RoutineDefinition::from_legacy_json(&null).is_ok());
}

#[test]
fn the_legacy_api_refuses_rather_than_drops_a_declared_authority() {
    let error = RoutineDefinition::from_legacy_json(&with_authority(r0_authority())).unwrap_err();
    assert!(error.contains("versioned definition API"), "{error}");
    assert!(RoutineDefinition::from_legacy_json(&valid_definition()).is_ok());
}
