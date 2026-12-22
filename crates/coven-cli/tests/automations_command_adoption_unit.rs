use coven_cli::internal::automations_store::{get_definition, list_definitions};
use coven_cli::internal::capability_negotiation::capability_profile;
use coven_cli::internal::command_adoption::*;
#[cfg(unix)]
use coven_cli::internal::contract::canonical_json::{canonicalize, sha256_hex};
use coven_cli::internal::contract::error::{
    AdoptionConflictOutcome, ErrorAdoption, ErrorCode, ErrorEnvelope,
};
use coven_cli::internal::contract::types::{AdoptionKey, PositiveInteger};
use coven_cli::internal::definition::RoutineDefinition;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn temp_store() -> (tempfile::TempDir, Connection) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.sqlite");
    let conn = coven_cli::internal::open_store(&path).unwrap();
    (temp, conn)
}

fn definition(id: &str, name: &str) -> Value {
    json!({
        "schemaVersion": 1,
        "id": id,
        "name": name,
        "status": "PAUSED",
        "rrule": "FREQ=DAILY;BYHOUR=9",
        "timezone": "local",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "prompt": "Do the thing."
    })
}

fn adoption_count(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM automation_command_adoptions",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn definition_event_count(conn: &Connection, automation_id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM automation_events
         WHERE stream_kind = 'automation' AND stream_id = ?1",
        [automation_id],
        |row| row.get(0),
    )
    .unwrap()
}

#[cfg(unix)]
fn definition_command_fingerprint(command: &DefinitionCommand) -> String {
    sha256_hex(&canonicalize(&canonical_command(command).unwrap()).unwrap())
}

fn legacy_v1_command_digest(command: &DefinitionCommand, kind: &str) -> String {
    let (command_name, definition, expected_revision) = match command {
        DefinitionCommand::Create { definition } => ("definition.create.v1", definition, None),
        DefinitionCommand::Revise {
            definition,
            expected_revision,
        } => ("definition.revise.v1", definition, *expected_revision),
        _ => panic!("legacy v1 definition digest requires create or revise"),
    };
    let value = match kind {
        "valid" => serde_json::to_value(RoutineDefinition::from_json(definition).unwrap())
            .expect("normalized definition serializes"),
        "invalid" | "unsupported" => lossless_json_fingerprint(definition),
        _ => panic!("unknown legacy definition preimage kind"),
    };
    let mut canonical = json!({
        "command": command_name,
        "definition": {
            "kind": kind,
            "value": value,
        },
    });
    if command_name == "definition.revise.v1" {
        canonical["expectedRevision"] = json!(expected_revision);
    }
    canonical_command_digest(&canonical).unwrap()
}

fn stored_capability_rejection(message: &str) -> (ErrorEnvelope, String) {
    let error = rejected(ErrorCode::CapabilityUnsupported, message, None)
        .error
        .unwrap();
    let stored = StoredResponse::Rejected {
        error: error.clone(),
    };
    (error, serde_json::to_string(&stored).unwrap())
}

#[test]
fn v1_definition_preimages_use_stable_wire_form_across_parser_and_profile_status() {
    use coven_cli::internal::capability_negotiation::{
        preflight_definition, preflight_definition_with_profile, VariantCapability,
    };

    let valid = definition("valid-wire-preimage", "Valid wire preimage");
    assert!(RoutineDefinition::from_json(&valid).is_ok());
    assert_eq!(
        adoption_definition_preimage(&valid).unwrap(),
        json!({
            "kind": "wire",
            "value": lossless_json_fingerprint(&valid),
        })
    );

    let mut parser_invalid = definition(
        "parser-invalid-wire-preimage",
        "Parser-invalid wire preimage",
    );
    parser_invalid["timezone"] = json!("not a valid timezone");
    assert!(RoutineDefinition::from_json(&parser_invalid).is_err());
    assert_eq!(
        adoption_definition_preimage(&parser_invalid).unwrap(),
        json!({
            "kind": "wire",
            "value": lossless_json_fingerprint(&parser_invalid),
        })
    );

    for mut non_flat in [
        definition("unsupported-flat-preimage", "Unsupported flat preimage"),
        definition("unsupported-rich-preimage", "Unsupported rich preimage"),
    ] {
        if non_flat["id"] == "unsupported-flat-preimage" {
            non_flat["outputTarget"] = json!("result.md");
        } else {
            non_flat["action"] = json!({
                "variant": "pipeline",
                "version": 1,
                "steps": [{"prompt": "First step"}]
            });
        }

        assert!(
            preflight_definition(&non_flat).is_some(),
            "fixture must currently be capability-unsupported"
        );
        assert_eq!(
            adoption_definition_preimage(&non_flat).unwrap(),
            json!({
                "kind": "wire",
                "value": lossless_json_fingerprint(&non_flat),
            })
        );
    }

    let mut promoted_definition = definition("promoted-flat-preimage", "Promoted flat preimage");
    promoted_definition["outputTarget"] = json!("result.md");
    let promoted_preimage = adoption_definition_preimage(&promoted_definition).unwrap();
    let mut promoted_profile = capability_profile().clone();
    promoted_profile
        .supported
        .delivery_policies
        .push(VariantCapability {
            variant: "outputTarget.atomic".to_owned(),
            profile: None,
            notes: None,
        });
    assert!(preflight_definition(&promoted_definition).is_some());
    assert_eq!(
        preflight_definition_with_profile(&promoted_definition, &promoted_profile),
        None
    );
    assert_eq!(
        adoption_definition_preimage(&promoted_definition).unwrap(),
        promoted_preimage
    );

    let mut withdrawn_definition = definition("withdrawn-flat-preimage", "Withdrawn flat preimage");
    withdrawn_definition["retry"] = json!({
        "maxAttempts": 2,
        "backoffPolicy": "none",
        "retryableClasses": ["runtime_unavailable"]
    });
    let withdrawn_preimage = adoption_definition_preimage(&withdrawn_definition).unwrap();
    let mut withdrawn_profile = capability_profile().clone();
    withdrawn_profile
        .supported
        .trigger_policies
        .retain(|supported| supported.variant != "retry.safe-classes");
    assert_eq!(preflight_definition(&withdrawn_definition), None);
    assert_eq!(
        preflight_definition_with_profile(&withdrawn_definition, &withdrawn_profile)
            .expect("withdrawn category must refuse the definition")
            .variant,
        "retry.safe-classes"
    );
    assert_eq!(
        adoption_definition_preimage(&withdrawn_definition).unwrap(),
        withdrawn_preimage
    );
}

#[test]
fn exact_replay_accepts_every_legacy_v1_definition_digest_form() {
    let (_temp, conn) = temp_store();
    let (stored_error, stored_response) =
        stored_capability_rejection("stored legacy capability rejection");

    for command_kind in ["create", "revise"] {
        for legacy_kind in ["valid", "invalid", "unsupported"] {
            let id = format!("legacy-{command_kind}-{legacy_kind}-digest");
            let body = definition(&id, "Legacy digest");
            let command = match command_kind {
                "create" => DefinitionCommand::Create {
                    definition: body.clone(),
                },
                "revise" => DefinitionCommand::Revise {
                    definition: body.clone(),
                    expected_revision: Some(7),
                },
                _ => unreachable!(),
            };
            let adoption_key = format!("adopt:{command_kind}:legacy-{legacy_kind}-digest:0001");
            conn.execute(
                "INSERT INTO automation_command_adoptions (
                    adoption_key, request_digest, command, automation_id, outcome,
                    revision, response_json, adopted_at
                 ) VALUES (?1, ?2, ?3, ?4, 'rejected', NULL, ?5, ?6)",
                params![
                    adoption_key,
                    legacy_v1_command_digest(&command, legacy_kind),
                    command_identity(&command).0,
                    id,
                    stored_response,
                    "2026-09-03T09:00:00.000Z",
                ],
            )
            .unwrap();

            let replay = execute_definition_command(
                &conn,
                &adoption_key,
                command.clone(),
                "2026-09-03T09:01:00.000Z",
                CommandAuthority::OwnerLocal,
            )
            .unwrap();

            assert_eq!(
                replay.outcome,
                DefinitionCommandOutcome::Rejected,
                "{command_kind} {legacy_kind}"
            );
            assert_eq!(
                replay.error,
                Some(stored_error.clone()),
                "{command_kind} {legacy_kind}"
            );

            if legacy_kind == "valid" {
                let mut default_explicit_body = body.clone();
                default_explicit_body["retry"] = json!({
                    "maxAttempts": 1,
                    "backoffPolicy": "none",
                    "retryableClasses": []
                });
                let default_explicit_command = match command_kind {
                    "create" => DefinitionCommand::Create {
                        definition: default_explicit_body,
                    },
                    "revise" => DefinitionCommand::Revise {
                        definition: default_explicit_body,
                        expected_revision: Some(7),
                    },
                    _ => unreachable!(),
                };
                assert_eq!(
                    legacy_v1_command_digest(&command, legacy_kind),
                    legacy_v1_command_digest(&default_explicit_command, legacy_kind),
                    "{command_kind} fixture must reproduce the old normalized digest alias"
                );
                let default_explicit = execute_definition_command(
                    &conn,
                    &adoption_key,
                    default_explicit_command,
                    "2026-09-03T09:01:30.000Z",
                    CommandAuthority::OwnerLocal,
                )
                .unwrap();
                assert_eq!(
                    default_explicit.error.as_ref().map(ErrorEnvelope::code),
                    Some(ErrorCode::AdoptionReplayMismatch),
                    "{command_kind} explicit default retry must not match an omitted retry"
                );
            }

            let mut changed_body = body.clone();
            changed_body["prompt"] = json!("Changed payload must not replay.");
            let changed_command = match command_kind {
                "create" => DefinitionCommand::Create {
                    definition: changed_body,
                },
                "revise" => DefinitionCommand::Revise {
                    definition: changed_body,
                    expected_revision: Some(7),
                },
                _ => unreachable!(),
            };
            let changed = execute_definition_command(
                &conn,
                &adoption_key,
                changed_command,
                "2026-09-03T09:02:00.000Z",
                CommandAuthority::OwnerLocal,
            )
            .unwrap();
            assert_eq!(
                changed.error.as_ref().map(ErrorEnvelope::code),
                Some(ErrorCode::AdoptionReplayMismatch),
                "{command_kind} {legacy_kind} changed payload"
            );

            if command_kind == "revise" {
                let changed_revision = execute_definition_command(
                    &conn,
                    &adoption_key,
                    DefinitionCommand::Revise {
                        definition: body,
                        expected_revision: Some(8),
                    },
                    "2026-09-03T09:03:00.000Z",
                    CommandAuthority::OwnerLocal,
                )
                .unwrap();
                assert_eq!(
                    changed_revision.error.as_ref().map(ErrorEnvelope::code),
                    Some(ErrorCode::AdoptionReplayMismatch),
                    "{legacy_kind} changed expectedRevision"
                );
            }
        }
    }

    assert_eq!(adoption_count(&conn), 6);
}

#[test]
fn exact_v1_validation_replay_sanitizes_legacy_response_and_mismatch_preserves_storage() {
    let (_temp, conn) = temp_store();

    for command_kind in ["create", "revise"] {
        let id = format!("legacy-secret-{command_kind}");
        let body = definition(&id, "Legacy secret response");
        let command = match command_kind {
            "create" => DefinitionCommand::Create {
                definition: body.clone(),
            },
            "revise" => DefinitionCommand::Revise {
                definition: body.clone(),
                expected_revision: Some(7),
            },
            _ => unreachable!(),
        };
        let current_revision = PositiveInteger::new(4).unwrap();
        let secret = format!("SECRET_{command_kind}_VALIDATION_VALUE");
        let legacy_error = ErrorEnvelope::try_new(
            ErrorCode::ValidationFailed,
            format!("legacy validation exposed {secret}"),
            true,
        )
        .unwrap()
        .with_details(BTreeMap::from([(
            "submittedValue".to_owned(),
            Value::String(secret.clone()),
        )]))
        .with_adoption(ErrorAdoption {
            key: AdoptionKey::new(format!("adopt:legacy:{command_kind}:secret")).unwrap(),
            conflict_outcome: Some(AdoptionConflictOutcome::Rejected),
        })
        .with_current_revision(current_revision);
        let legacy_response = serde_json::to_string(&StoredResponse::Rejected {
            error: legacy_error,
        })
        .unwrap();
        let adoption_key = format!("adopt:{command_kind}:legacy-secret:0001");
        conn.execute(
            "INSERT INTO automation_command_adoptions (
                adoption_key, request_digest, command, automation_id, outcome,
                revision, response_json, adopted_at
             ) VALUES (?1, ?2, ?3, ?4, 'rejected', 4, ?5, ?6)",
            params![
                adoption_key,
                legacy_v1_command_digest(&command, "valid"),
                command_identity(&command).0,
                id,
                legacy_response,
                "2026-09-03T09:00:00.000Z",
            ],
        )
        .unwrap();

        let replay = execute_definition_command(
            &conn,
            &adoption_key,
            command.clone(),
            "2026-09-03T09:01:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();
        assert_eq!(replay.outcome, DefinitionCommandOutcome::Rejected);
        let replay_error = replay.error.as_ref().unwrap();
        assert_eq!(replay_error.code(), ErrorCode::ValidationFailed);
        assert_eq!(
            replay_error.message.as_str(),
            DEFINITION_VALIDATION_FAILED_MESSAGE
        );
        assert!(!replay_error.retryable);
        assert!(replay_error.details.is_none());
        assert!(replay_error.adoption.is_none());
        assert_eq!(
            replay_error.current_revision.map(PositiveInteger::get),
            Some(4)
        );
        let replay_json = serde_json::to_string(replay_error).unwrap();
        assert!(!replay_json.contains(&secret));

        let sanitized_response: String = conn
            .query_row(
                "SELECT response_json
                 FROM automation_command_adoptions
                 WHERE adoption_key = ?1",
                [&adoption_key],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sanitized_response.contains(&secret));
        assert_eq!(
            sanitized_response,
            serde_json::to_string(&StoredResponse::Rejected {
                error: replay_error.clone(),
            })
            .unwrap()
        );

        let repeated = execute_definition_command(
            &conn,
            &adoption_key,
            command.clone(),
            "2026-09-03T09:02:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();
        assert_eq!(repeated.error, replay.error);
        let repeated_response: String = conn
            .query_row(
                "SELECT response_json
                 FROM automation_command_adoptions
                 WHERE adoption_key = ?1",
                [&adoption_key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(repeated_response, sanitized_response);

        let mismatch_key = format!("adopt:{command_kind}:legacy-secret-mismatch:0001");
        let mismatch_secret = format!("SECRET_{command_kind}_MISMATCH_VALUE");
        let mismatch_error = ErrorEnvelope::try_new(
            ErrorCode::ValidationFailed,
            format!("legacy validation exposed {mismatch_secret}"),
            false,
        )
        .unwrap()
        .with_details(BTreeMap::from([(
            "submittedValue".to_owned(),
            Value::String(mismatch_secret.clone()),
        )]));
        let mismatch_response = serde_json::to_string(&StoredResponse::Rejected {
            error: mismatch_error,
        })
        .unwrap();
        conn.execute(
            "INSERT INTO automation_command_adoptions (
                adoption_key, request_digest, command, automation_id, outcome,
                revision, response_json, adopted_at
             ) VALUES (?1, ?2, ?3, ?4, 'rejected', NULL, ?5, ?6)",
            params![
                mismatch_key,
                legacy_v1_command_digest(&command, "valid"),
                command_identity(&command).0,
                id,
                mismatch_response,
                "2026-09-03T09:00:00.000Z",
            ],
        )
        .unwrap();
        let mut changed_body = body;
        changed_body["retry"] = json!({
            "maxAttempts": 1,
            "backoffPolicy": "none",
            "retryableClasses": []
        });
        let changed_command = match command_kind {
            "create" => DefinitionCommand::Create {
                definition: changed_body,
            },
            "revise" => DefinitionCommand::Revise {
                definition: changed_body,
                expected_revision: Some(7),
            },
            _ => unreachable!(),
        };
        let mismatch = execute_definition_command(
            &conn,
            &mismatch_key,
            changed_command,
            "2026-09-03T09:03:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();
        assert_eq!(
            mismatch.error.as_ref().map(ErrorEnvelope::code),
            Some(ErrorCode::AdoptionReplayMismatch)
        );
        let unchanged_response: String = conn
            .query_row(
                "SELECT response_json
                 FROM automation_command_adoptions
                 WHERE adoption_key = ?1",
                [&mismatch_key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unchanged_response, mismatch_response);
        assert!(unchanged_response.contains(&mismatch_secret));
    }
}

#[test]
fn reservations_accept_every_legacy_v1_definition_digest_form_only_for_exact_commands() {
    let (_temp, conn) = temp_store();

    for command_kind in ["create", "revise"] {
        for legacy_kind in ["valid", "invalid", "unsupported"] {
            let id = format!("reserved-{command_kind}-{legacy_kind}-digest");
            let body = definition(&id, "Reserved legacy digest");
            let command = match command_kind {
                "create" => DefinitionCommand::Create {
                    definition: body.clone(),
                },
                "revise" => DefinitionCommand::Revise {
                    definition: body.clone(),
                    expected_revision: Some(3),
                },
                _ => unreachable!(),
            };
            let adoption_key = format!("adopt:{command_kind}:reserved-{legacy_kind}-digest:0001");
            conn.execute(
                "INSERT INTO automation_command_reservations (
                     adoption_key, request_digest, command, reserved_at
                 ) VALUES (?1, ?2, ?3, ?4)",
                params![
                    adoption_key,
                    legacy_v1_command_digest(&command, legacy_kind),
                    command_identity(&command).0,
                    "2026-09-03T09:00:00.000Z",
                ],
            )
            .unwrap();

            let pending = execute_definition_command(
                &conn,
                &adoption_key,
                command.clone(),
                "2026-09-03T09:01:00.000Z",
                CommandAuthority::OwnerLocal,
            )
            .unwrap();
            assert_eq!(
                pending.error.as_ref().map(ErrorEnvelope::code),
                Some(ErrorCode::CancelPending),
                "{command_kind} {legacy_kind}"
            );

            let mut changed_body = body;
            changed_body["name"] = json!("Changed reservation payload");
            let changed_command = match command_kind {
                "create" => DefinitionCommand::Create {
                    definition: changed_body,
                },
                "revise" => DefinitionCommand::Revise {
                    definition: changed_body,
                    expected_revision: Some(3),
                },
                _ => unreachable!(),
            };
            let mismatch = execute_definition_command(
                &conn,
                &adoption_key,
                changed_command,
                "2026-09-03T09:02:00.000Z",
                CommandAuthority::OwnerLocal,
            )
            .unwrap();
            assert_eq!(
                mismatch.error.as_ref().map(ErrorEnvelope::code),
                Some(ErrorCode::AdoptionReplayMismatch),
                "{command_kind} {legacy_kind} changed payload"
            );
        }
    }
}

#[test]
fn unsupported_create_is_durably_rejected_without_mutation_or_event() {
    let (_temp, conn) = temp_store();
    let mut unsupported = definition("unsupported-create", "Unsupported");
    unsupported["outputTarget"] = json!("result.md");
    let command = DefinitionCommand::Create {
        definition: unsupported.clone(),
    };

    let first = execute_definition_command(
        &conn,
        "adopt:create:unsupported:0001",
        command.clone(),
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(first.outcome, DefinitionCommandOutcome::Rejected);
    let first_error = first.error.as_ref().unwrap();
    assert_eq!(first_error.code(), ErrorCode::CapabilityUnsupported);
    let first_error = serde_json::to_value(first_error).unwrap();
    assert_eq!(
        first_error["details"],
        json!({
            "contractProfile": "coven.automations.v1",
            "reason": "The wire shape is reserved, but no current implementation has a pinned-revision, crash-recoverable delivery state machine. Refuse with CAPABILITY_UNSUPPORTED.",
            "variant": "outputTarget.atomic"
        })
    );
    assert!(get_definition(&conn, "unsupported-create")
        .unwrap()
        .is_none());
    assert_eq!(definition_event_count(&conn, "unsupported-create"), 0);
    assert_eq!(adoption_count(&conn), 1);

    let replay = execute_definition_command(
        &conn,
        "adopt:create:unsupported:0001",
        command,
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        serde_json::to_value(replay.error.unwrap()).unwrap(),
        first_error
    );
    assert_eq!(adoption_count(&conn), 1);
    assert_eq!(definition_event_count(&conn, "unsupported-create"), 0);

    unsupported["outputTarget"] = json!("different.md");
    let mismatch = execute_definition_command(
        &conn,
        "adopt:create:unsupported:0001",
        DefinitionCommand::Create {
            definition: unsupported,
        },
        "2026-09-03T09:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(
        mismatch.error.unwrap().code(),
        ErrorCode::AdoptionReplayMismatch
    );
    assert_eq!(adoption_count(&conn), 1);
    assert_eq!(definition_event_count(&conn, "unsupported-create"), 0);
}

#[test]
fn unsupported_partial_create_remains_a_durable_validation_rejection() {
    let (_temp, conn) = temp_store();
    let command = DefinitionCommand::Create {
        definition: json!({"misfire": "backfill"}),
    };

    let first = execute_definition_command(
        &conn,
        "adopt:create:partial-unsupported:0001",
        command.clone(),
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(first.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        first.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::ValidationFailed)
    );
    assert_eq!(adoption_count(&conn), 1);
    assert!(list_definitions(&conn).unwrap().is_empty());

    let replay = execute_definition_command(
        &conn,
        "adopt:create:partial-unsupported:0001",
        command,
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(replay.error, first.error);
    assert_eq!(adoption_count(&conn), 1);

    let changed = execute_definition_command(
        &conn,
        "adopt:create:partial-unsupported:0001",
        DefinitionCommand::Create {
            definition: definition("partial-unsupported", "Corrected"),
        },
        "2026-09-03T09:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(
        changed.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::AdoptionReplayMismatch)
    );
    assert!(list_definitions(&conn).unwrap().is_empty());
}

#[test]
fn unsupported_create_does_not_mask_independent_validation_failures() {
    let (_temp, conn) = temp_store();

    let mut malformed_retry = definition("malformed-retry", "Malformed retry");
    malformed_retry["outputTarget"] = json!("result.md");
    malformed_retry["retry"] = json!({
        "maxAttempts": 3,
        "backoffPolicy": ["linear"]
    });

    let mut unknown_field = definition("unknown-field", "Unknown field");
    unknown_field["outputTarget"] = json!("result.md");
    unknown_field["futureField"] = json!("must fail closed");

    let mut malformed_rich_policy = definition("malformed-rich-policy", "Malformed rich policy");
    malformed_rich_policy["outputTarget"] = json!("result.md");
    malformed_rich_policy["policies"] = json!({
        "retry": {
            "maxAttempts": 2,
            "backoffPolicy": "none",
            "retryableClasses": "runtime_unavailable"
        }
    });

    let mut malformed_rrule = definition("malformed-rrule", "Malformed RRULE");
    malformed_rrule["outputTarget"] = json!("result.md");
    malformed_rrule["rrule"] = json!("FREQ=DAILY;BYHOUR=not-a-number");

    let mut malformed_retention = definition("malformed-retention", "Malformed retention");
    malformed_retention["outputTarget"] = json!("result.md");
    malformed_retention["policies"] = json!({
        "retention": {
            "occurrenceHistory": {"classification": 1}
        }
    });

    for (index, invalid) in [
        malformed_retry,
        unknown_field,
        malformed_rich_policy,
        malformed_rrule,
        malformed_retention,
    ]
    .into_iter()
    .enumerate()
    {
        let response = execute_definition_command(
            &conn,
            &format!("adopt:create:unsupported-invalid:{index:04}"),
            DefinitionCommand::Create {
                definition: invalid,
            },
            "2026-09-03T09:00:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();

        assert_eq!(
            response.error.as_ref().map(ErrorEnvelope::code),
            Some(ErrorCode::ValidationFailed),
            "case {index}"
        );
    }

    assert_eq!(adoption_count(&conn), 5);
    assert!(list_definitions(&conn).unwrap().is_empty());
}

#[test]
fn v1_create_and_revise_validation_failures_are_secret_free_and_durable() {
    let (_temp, conn) = temp_store();
    let cases = [
        (
            "retryable-class",
            "SECRET_RETRYABLE_CLASS must not escape",
            {
                let mut value = definition("secret-retryable-class", "Secret retry class");
                value["retry"] = json!({
                    "maxAttempts": 2,
                    "backoffPolicy": "none",
                    "retryableClasses": ["SECRET_RETRYABLE_CLASS must not escape"]
                });
                value
            },
        ),
        (
            "union-discriminator",
            "SECRET_UNION_DISCRIMINATOR must not escape",
            {
                let mut value =
                    definition("secret-union-discriminator", "Secret union discriminator");
                value["action"] = json!({
                    "variant": "SECRET_UNION_DISCRIMINATOR must not escape",
                    "version": 1
                });
                value
            },
        ),
        ("timezone", "SECRET_TIMEZONE must not escape", {
            let mut value = definition("secret-timezone", "Secret timezone");
            value["timezone"] = json!("SECRET_TIMEZONE must not escape");
            value
        }),
        ("rrule", "SECRET_RRULE_VALUE", {
            let mut value = definition("secret-rrule", "Secret RRULE");
            value["rrule"] = json!("FREQ=DAILY;BYHOUR=SECRET_RRULE_VALUE");
            value
        }),
    ];

    for command_kind in ["create", "revise"] {
        for (case, secret, invalid) in &cases {
            let command = match command_kind {
                "create" => DefinitionCommand::Create {
                    definition: invalid.clone(),
                },
                "revise" => DefinitionCommand::Revise {
                    definition: invalid.clone(),
                    expected_revision: Some(1),
                },
                _ => unreachable!(),
            };
            let adoption_key = format!("adopt:{command_kind}:secret-free-{case}:0001");
            let first = execute_definition_command(
                &conn,
                &adoption_key,
                command.clone(),
                "2026-09-03T09:00:00.000Z",
                CommandAuthority::OwnerLocal,
            )
            .unwrap();

            assert_eq!(
                first.error.as_ref().map(ErrorEnvelope::code),
                Some(ErrorCode::ValidationFailed),
                "{command_kind} {case}"
            );
            assert_eq!(
                first.error.as_ref().map(|error| error.message.as_str()),
                Some("automation definition failed validation"),
                "{command_kind} {case}"
            );
            let first_error = serde_json::to_string(first.error.as_ref().unwrap()).unwrap();
            assert!(!first_error.contains(secret), "{command_kind} {case}");
            assert!(
                !first_error.contains("CAPABILITY_UNSUPPORTED"),
                "{command_kind} {case}"
            );

            let stored_json: String = conn
                .query_row(
                    "SELECT response_json
                     FROM automation_command_adoptions
                     WHERE adoption_key = ?1",
                    [&adoption_key],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(!stored_json.contains(secret), "{command_kind} {case}");
            assert!(
                stored_json.contains("automation definition failed validation"),
                "{command_kind} {case}"
            );

            let replay = execute_definition_command(
                &conn,
                &adoption_key,
                command,
                "2026-09-03T09:01:00.000Z",
                CommandAuthority::OwnerLocal,
            )
            .unwrap();
            assert_eq!(replay.error, first.error, "{command_kind} {case} replay");
            let replay_error = serde_json::to_string(replay.error.as_ref().unwrap()).unwrap();
            assert!(
                !replay_error.contains(secret),
                "{command_kind} {case} replay"
            );
        }
    }
}

#[test]
fn rich_policy_variants_are_refused_only_when_the_flat_definition_is_valid() {
    let (_temp, conn) = temp_store();

    let mut retry = definition("unsupported-retry-class", "Unsupported retry class");
    retry["policies"] = json!({
        "retry": {
            "maxAttempts": 2,
            "backoffPolicy": "none",
            "retryableClasses": ["transient_dispatch", "ambiguous"]
        }
    });
    let retry_response = execute_definition_command(
        &conn,
        "adopt:create:unsupported-retry-class:0001",
        DefinitionCommand::Create { definition: retry },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(
        retry_response.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::CapabilityUnsupported)
    );
    assert_eq!(
        serde_json::to_value(retry_response.error.unwrap()).unwrap()["details"]["variant"],
        "retry.safe-classes.ambiguous"
    );

    let mut retention = definition("unsupported-retention", "Unsupported retention");
    retention["policies"] = json!({
        "retention": {
            "occurrenceHistory": {"classification": "standard"},
            "receipts": {"classification": "extended"}
        }
    });
    let retention_response = execute_definition_command(
        &conn,
        "adopt:create:unsupported-retention:0001",
        DefinitionCommand::Create {
            definition: retention,
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(
        retention_response.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::CapabilityUnsupported)
    );
    assert_eq!(
        serde_json::to_value(retention_response.error.unwrap()).unwrap()["details"]["variant"],
        "retention.extended"
    );

    assert_eq!(adoption_count(&conn), 2);
    assert!(list_definitions(&conn).unwrap().is_empty());
}

#[test]
fn unsupported_revise_is_durably_rejected_without_revision_or_event_change() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:revise-target:0001",
        DefinitionCommand::Create {
            definition: definition("revise-target", "Original"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(definition_event_count(&conn, "revise-target"), 1);

    let mut unsupported = definition("revise-target", "Must not land");
    unsupported["misfire"] = json!("backfill");
    let command = DefinitionCommand::Revise {
        definition: unsupported.clone(),
        expected_revision: Some(1),
    };
    let first = execute_definition_command(
        &conn,
        "adopt:revise:unsupported:0002",
        command.clone(),
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(first.outcome, DefinitionCommandOutcome::Rejected);
    let first_error = first.error.as_ref().unwrap();
    assert_eq!(first_error.code(), ErrorCode::CapabilityUnsupported);
    let first_error = serde_json::to_value(first_error).unwrap();
    assert_eq!(first_error["details"]["variant"], "misfire.backfill");
    assert_eq!(
        first_error["details"]["contractProfile"],
        "coven.automations.v1"
    );
    let stored = get_definition(&conn, "revise-target").unwrap().unwrap();
    assert_eq!(stored.revision, 1);
    assert!(stored.definition_json.contains(r#""name":"Original""#));
    assert_eq!(definition_event_count(&conn, "revise-target"), 1);

    let replay = execute_definition_command(
        &conn,
        "adopt:revise:unsupported:0002",
        command,
        "2026-09-03T09:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        serde_json::to_value(replay.error.unwrap()).unwrap(),
        first_error
    );
    assert_eq!(definition_event_count(&conn, "revise-target"), 1);

    unsupported["misfire"] = json!("all");
    let mismatch = execute_definition_command(
        &conn,
        "adopt:revise:unsupported:0002",
        DefinitionCommand::Revise {
            definition: unsupported,
            expected_revision: Some(1),
        },
        "2026-09-03T09:03:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(
        mismatch.error.unwrap().code(),
        ErrorCode::AdoptionReplayMismatch
    );
    assert_eq!(adoption_count(&conn), 2);
    assert_eq!(definition_event_count(&conn, "revise-target"), 1);
}

#[test]
fn legacy_create_keeps_output_target_validation_behavior() {
    let (_temp, conn) = temp_store();
    let mut unsupported = definition("legacy-output", "Legacy output");
    unsupported["outputTarget"] = json!("result.md");

    let response = execute_definition_command(
        &conn,
        "legacy-output-target",
        DefinitionCommand::LegacyCreate {
            definition: unsupported,
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(response.error.unwrap().code(), ErrorCode::ValidationFailed);
}

#[test]
fn adoption_ledger_blocks_arbitrary_updates_and_deletes() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:immutable:0001",
        DefinitionCommand::Create {
            definition: definition("immutable", "Immutable"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert!(conn
        .execute(
            "UPDATE automation_command_adoptions
             SET request_digest = 'changed'
             WHERE adoption_key = 'adopt:create:immutable:0001'",
            [],
        )
        .is_err());
    assert!(conn
        .execute(
            "UPDATE automation_command_adoptions
             SET response_json = '{\"outcome\":\"rejected\",\"error\":{\"code\":\"VALIDATION_FAILED\",\"httpStatus\":400,\"message\":\"automation definition failed validation\",\"retryable\":false}}'
             WHERE adoption_key = 'adopt:create:immutable:0001'",
            [],
        )
        .is_err());
    for rowid_alias in ["rowid", "_rowid_", "oid"] {
        assert!(conn
            .execute(
                &format!(
                    "UPDATE automation_command_adoptions
                     SET {rowid_alias} = {rowid_alias} + 1
                     WHERE adoption_key = 'adopt:create:immutable:0001'"
                ),
                [],
            )
            .is_err());
    }
    assert!(conn
        .execute(
            "DELETE FROM automation_command_adoptions
             WHERE adoption_key = 'adopt:create:immutable:0001'",
            [],
        )
        .is_err());
    assert_eq!(adoption_count(&conn), 1);
}

#[test]
fn startup_rejects_keys_that_are_both_reserved_and_adopted() {
    let (_temp, conn) = temp_store();
    conn.execute(
        "INSERT INTO automation_command_reservations (
             adoption_key, request_digest, command, reserved_at
         ) VALUES (?1, 'digest', 'definition.create.v1', ?2)",
        params![
            "adopt:create:reservation-adoption-collision",
            "2026-09-03T09:00:00.000Z"
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO automation_command_adoptions (
             adoption_key, request_digest, command, automation_id, outcome,
             revision, response_json, adopted_at
         ) VALUES (?1, 'digest', 'definition.create.v1', NULL, 'rejected',
                   NULL, ?2, ?3)",
        params![
            "adopt:create:reservation-adoption-collision",
            r#"{"outcome":"rejected","error":{"code":"VALIDATION_FAILED","message":"invalid","retryable":false}}"#,
            "2026-09-03T09:00:00.000Z"
        ],
    )
    .unwrap();

    let error = ensure_global_adoption_key_guards(&conn)
        .expect_err("startup must reject split command adoption ownership");
    assert!(
        error.to_string().contains("is both reserved and adopted"),
        "{error:#}"
    );
}

#[test]
fn invalid_adoption_key_is_a_typed_validation_rejection() {
    let (_temp, conn) = temp_store();
    let rejected = execute_definition_command(
        &conn,
        "short",
        DefinitionCommand::Create {
            definition: definition("invalid-key", "Invalid key"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(rejected.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        rejected.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::ValidationFailed)
    );
    assert!(list_definitions(&conn).unwrap().is_empty());
    assert_eq!(adoption_count(&conn), 0);
}

#[test]
fn unsafe_integer_payload_is_durably_rejected_instead_of_returning_internal_error() {
    let (_temp, conn) = temp_store();
    let mut invalid = definition("unsafe-integer", "Unsafe integer");
    invalid["timeoutMinutes"] = json!(9_007_199_254_740_992_u64);

    let rejected = execute_definition_command(
        &conn,
        "adopt:create:unsafe-integer:0001",
        DefinitionCommand::Create {
            definition: invalid,
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(rejected.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        rejected.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::ValidationFailed)
    );
    assert_eq!(adoption_count(&conn), 1);

    let changed = execute_definition_command(
        &conn,
        "adopt:create:unsafe-integer:0001",
        DefinitionCommand::Create {
            definition: definition("unsafe-integer", "Corrected"),
        },
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(
        changed.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::AdoptionReplayMismatch)
    );
    assert!(list_definitions(&conn).unwrap().is_empty());
    assert_eq!(adoption_count(&conn), 1);
}

#[test]
fn changed_wire_payload_does_not_replay_first_result() {
    let (_temp, conn) = temp_store();
    let command = DefinitionCommand::Create {
        definition: definition("daily", "Daily"),
    };
    let mut replay_definition = definition("daily", "Daily");
    replay_definition["familiarId"] = Value::Null;

    let first = execute_definition_command(
        &conn,
        "adopt:create:daily:0001",
        command,
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let replay = execute_definition_command(
        &conn,
        "adopt:create:daily:0001",
        DefinitionCommand::Create {
            definition: replay_definition,
        },
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(first.outcome, DefinitionCommandOutcome::Committed);
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        replay.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::AdoptionReplayMismatch)
    );
    assert_eq!(first.revision, Some(1));
    assert_eq!(list_definitions(&conn).unwrap().len(), 1);
    assert_eq!(adoption_count(&conn), 1);
}

#[cfg(unix)]
#[test]
fn local_command_fingerprint_is_stable_across_timezone_environments() {
    const CHILD_ENV: &str = "COVEN_TEST_LOCAL_COMMAND_FINGERPRINT_CHILD";
    const TEST_NAME: &str = "local_command_fingerprint_is_stable_across_timezone_environments";

    if std::env::var_os(CHILD_ENV).is_some() {
        let command = DefinitionCommand::Create {
            definition: definition("stable-local-fingerprint", "Stable local fingerprint"),
        };
        let canonical = canonical_command(&command).unwrap();
        assert_eq!(canonical["definition"]["kind"], "wire");
        // Serial libtest leaves its progress prefix on the current line.
        // Start a fresh line so the parent can keep matching the exact marker.
        println!("\nfingerprint={}", definition_command_fingerprint(&command));
        return;
    }

    let fingerprint_for = |timezone: &str| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_ENV, "1")
            .env("TZ", timezone)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child fingerprint assertion failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("fingerprint="))
            .expect("child emitted fingerprint")
            .to_owned()
    };

    assert_eq!(
        fingerprint_for("Pacific/Kiritimati"),
        fingerprint_for("America/Chicago")
    );
}

#[cfg(unix)]
#[test]
fn local_resolution_failure_is_durably_rejected_and_replayed() {
    const CHILD_ENV: &str = "COVEN_TEST_LOCAL_RESOLUTION_REJECTION_CHILD";
    const TEST_NAME: &str = "local_resolution_failure_is_durably_rejected_and_replayed";
    const SECRET: &str = "SECRET_TZ_OVERRIDE must not escape";

    if std::env::var_os(CHILD_ENV).is_some() {
        let (_temp, conn) = temp_store();
        let command = DefinitionCommand::Create {
            definition: definition("local-resolution-failure", "Local resolution failure"),
        };
        unsafe {
            std::env::set_var("TZ", SECRET);
        }
        let first = execute_definition_command(
            &conn,
            "adopt:create:local-resolution-failure:0001",
            command.clone(),
            "2026-09-03T09:00:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();

        assert_eq!(first.outcome, DefinitionCommandOutcome::Rejected);
        assert_eq!(
            first.error.as_ref().map(ErrorEnvelope::code),
            Some(ErrorCode::ValidationFailed)
        );
        assert_eq!(
            first.error.as_ref().map(|error| error.message.as_str()),
            Some("automation definition failed validation")
        );
        assert!(!serde_json::to_string(first.error.as_ref().unwrap())
            .unwrap()
            .contains(SECRET));
        assert!(get_definition(&conn, "local-resolution-failure")
            .unwrap()
            .is_none());
        assert_eq!(definition_event_count(&conn, "local-resolution-failure"), 0);
        assert_eq!(adoption_count(&conn), 1);
        let stored_json: String = conn
            .query_row(
                "SELECT response_json
                 FROM automation_command_adoptions
                 WHERE adoption_key = 'adopt:create:local-resolution-failure:0001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!stored_json.contains(SECRET));

        unsafe {
            std::env::set_var("TZ", "Pacific/Kiritimati");
        }
        let replay = execute_definition_command(
            &conn,
            "adopt:create:local-resolution-failure:0001",
            command,
            "2026-09-03T09:01:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();

        assert_eq!(replay.outcome, DefinitionCommandOutcome::Rejected);
        assert_eq!(replay.error, first.error);
        assert!(get_definition(&conn, "local-resolution-failure")
            .unwrap()
            .is_none());
        assert_eq!(definition_event_count(&conn, "local-resolution-failure"), 0);
        assert_eq!(adoption_count(&conn), 1);
        return;
    }

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(CHILD_ENV, "1")
        .status()
        .unwrap();

    assert!(status.success(), "child timezone assertion failed");
}

#[cfg(unix)]
#[test]
fn revise_local_resolution_failure_is_durable_without_mutation_or_event() {
    const CHILD_ENV: &str = "COVEN_TEST_REVISE_LOCAL_RESOLUTION_REJECTION_CHILD";
    const TEST_NAME: &str = "revise_local_resolution_failure_is_durable_without_mutation_or_event";

    if std::env::var_os(CHILD_ENV).is_some() {
        let (_temp, conn) = temp_store();
        let mut original = definition("local-revise-failure", "Original");
        original["timezone"] = json!("utc");
        execute_definition_command(
            &conn,
            "adopt:create:local-revise-failure:0001",
            DefinitionCommand::Create {
                definition: original,
            },
            "2026-09-03T09:00:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();

        let command = DefinitionCommand::Revise {
            definition: definition("local-revise-failure", "Must not land"),
            expected_revision: Some(1),
        };
        unsafe {
            std::env::set_var("TZ", ":/tmp/coven-invalid-zoneinfo");
        }
        let first = execute_definition_command(
            &conn,
            "adopt:revise:local-resolution-failure:0002",
            command.clone(),
            "2026-09-03T09:01:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();

        assert_eq!(
            first.error.as_ref().map(ErrorEnvelope::code),
            Some(ErrorCode::ValidationFailed)
        );
        let stored = get_definition(&conn, "local-revise-failure")
            .unwrap()
            .unwrap();
        assert_eq!(stored.revision, 1);
        assert_eq!(stored.name, "Original");
        assert_eq!(definition_event_count(&conn, "local-revise-failure"), 1);

        unsafe {
            std::env::set_var("TZ", "America/Chicago");
        }
        let replay = execute_definition_command(
            &conn,
            "adopt:revise:local-resolution-failure:0002",
            command,
            "2026-09-03T09:02:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();

        assert_eq!(replay.outcome, DefinitionCommandOutcome::Rejected);
        assert_eq!(replay.error, first.error);
        let stored = get_definition(&conn, "local-revise-failure")
            .unwrap()
            .unwrap();
        assert_eq!(stored.revision, 1);
        assert_eq!(stored.name, "Original");
        assert_eq!(definition_event_count(&conn, "local-revise-failure"), 1);
        assert_eq!(adoption_count(&conn), 2);
        return;
    }

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(CHILD_ENV, "1")
        .status()
        .unwrap();

    assert!(status.success(), "child timezone assertion failed");
}

#[cfg(unix)]
#[test]
fn local_compatibility_input_persists_the_exact_tz_override() {
    const CHILD_ENV: &str = "COVEN_TEST_LOCAL_PERSISTENCE_CHILD";
    const TEST_NAME: &str = "local_compatibility_input_persists_the_exact_tz_override";

    if std::env::var_os(CHILD_ENV).is_some() {
        let (_temp, conn) = temp_store();
        let response = execute_definition_command(
            &conn,
            "adopt:create:exact-local-normalized:0001",
            DefinitionCommand::Create {
                definition: definition("exact-local-normalized", "Exact local normalized"),
            },
            "2026-09-03T09:00:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();

        assert_eq!(response.outcome, DefinitionCommandOutcome::Committed);
        let record = get_definition(&conn, "exact-local-normalized")
            .unwrap()
            .unwrap();
        let stored: Value = serde_json::from_str(&record.definition_json).unwrap();
        assert_eq!(stored["timezone"], "Pacific/Kiritimati");
        assert_eq!(
            response.result.unwrap()["routine"]["timezone"],
            "Pacific/Kiritimati"
        );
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
fn local_compatibility_input_is_resolved_before_commit() {
    let (_temp, conn) = temp_store();

    let response = execute_definition_command(
        &conn,
        "adopt:create:local-normalized:0001",
        DefinitionCommand::Create {
            definition: definition("local-normalized", "Local normalized"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(response.outcome, DefinitionCommandOutcome::Committed);
    let record = get_definition(&conn, "local-normalized").unwrap().unwrap();
    let stored: Value = serde_json::from_str(&record.definition_json).unwrap();
    assert_ne!(stored["timezone"], "local");
    assert_eq!(
        response.result.unwrap()["routine"]["timezone"],
        stored["timezone"]
    );
}

#[test]
fn unknown_iana_timezone_is_a_durable_validation_rejection() {
    let (_temp, conn) = temp_store();
    let mut invalid = definition("invalid-timezone", "Invalid timezone");
    invalid["timezone"] = json!("Mars/Olympus");

    let response = execute_definition_command(
        &conn,
        "adopt:create:invalid-timezone:0001",
        DefinitionCommand::Create {
            definition: invalid,
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(response.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        response.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::ValidationFailed)
    );
    assert_eq!(
        response.error.unwrap().message.as_str(),
        "automation definition failed validation"
    );
    assert!(get_definition(&conn, "invalid-timezone").unwrap().is_none());
    assert_eq!(adoption_count(&conn), 1);
}

#[test]
fn committed_definition_command_appends_one_typed_event_and_replay_appends_none() {
    let (_temp, conn) = temp_store();
    let command = DefinitionCommand::Create {
        definition: definition("evented", "Evented"),
    };

    let first = execute_definition_command(
        &conn,
        "adopt:create:evented:0001",
        command.clone(),
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let replay = execute_definition_command(
        &conn,
        "adopt:create:evented:0001",
        command,
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    let events: Vec<(i64, String)> = conn
        .prepare(
            "SELECT sequence, event_json
             FROM automation_events
             WHERE stream_kind = 'automation' AND stream_id = 'evented'
             ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 0);
    let event: coven_cli::internal::contract::types::EventEnvelope =
        serde_json::from_str(&events[0].1).unwrap();
    let value = serde_json::to_value(event).unwrap();
    assert_eq!(value["schemaVersion"], "coven.automations.v1");
    assert_eq!(
        value["stream"],
        json!({"kind": "automation", "id": "evented"})
    );
    assert_eq!(value["automationId"], "evented");
    assert_eq!(value["kind"], "definition.created");
    assert_eq!(value["payload"]["revision"], 1);
    assert_eq!(
        value["causation"]["adoptionKey"],
        "adopt:create:evented:0001"
    );
    assert_eq!(first.event_ref, replay.event_ref);
    assert_eq!(first.event_ref.unwrap().sequence.get(), 0);
}

#[test]
fn definition_lifecycle_events_are_gapless_and_rejections_append_nothing() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:lifecycle:0001",
        DefinitionCommand::Create {
            definition: definition("lifecycle", "Lifecycle"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let mut revised = definition("lifecycle", "Lifecycle revised");
    revised["status"] = json!("ACTIVE");
    execute_definition_command(
        &conn,
        "adopt:revise:lifecycle:0002",
        DefinitionCommand::Revise {
            definition: revised.clone(),
            expected_revision: Some(1),
        },
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let rejected = execute_definition_command(
        &conn,
        "adopt:revise:lifecycle:stale",
        DefinitionCommand::Revise {
            definition: revised,
            expected_revision: Some(1),
        },
        "2026-09-03T09:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(rejected.outcome, DefinitionCommandOutcome::Rejected);
    execute_definition_command(
        &conn,
        "adopt:tombstone:lifecycle:0003",
        DefinitionCommand::Delete {
            automation_id: "lifecycle".to_owned(),
            expected_revision: Some(2),
        },
        "2026-09-03T09:03:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    let events: Vec<Value> = conn
        .prepare(
            "SELECT event_json
             FROM automation_events
             WHERE stream_kind = 'automation' AND stream_id = 'lifecycle'
             ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect();
    assert_eq!(events.len(), 3);
    assert_eq!(
        events
            .iter()
            .map(|event| event["sequence"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(
        events
            .iter()
            .map(|event| event["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "definition.created",
            "definition.revised",
            "definition.tombstoned"
        ]
    );
    assert_eq!(events[0]["payload"]["revision"], 1);
    assert_eq!(events[1]["payload"]["revision"], 2);
    assert_eq!(events[1]["payload"]["lifecycleState"], "active");
    assert_eq!(events[2]["payload"]["revision"], 3);
    assert_eq!(events[2]["payload"]["lifecycleState"], "tombstoned");
}

#[test]
fn event_append_failure_rolls_back_definition_and_adoption() {
    let (_temp, conn) = temp_store();
    conn.execute_batch(
        "CREATE TRIGGER reject_automation_event
         BEFORE INSERT ON automation_events
         BEGIN
             SELECT RAISE(ABORT, 'synthetic event failure');
         END;",
    )
    .unwrap();

    let error = execute_definition_command(
        &conn,
        "adopt:create:atomic-event:0001",
        DefinitionCommand::Create {
            definition: definition("atomic-event", "Atomic event"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("synthetic event failure"));
    assert!(get_definition(&conn, "atomic-event").unwrap().is_none());
    assert_eq!(adoption_count(&conn), 0);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM automation_events", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM automation_event_stream_heads",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        0
    );
}

#[test]
fn committed_legacy_no_op_delete_does_not_fabricate_a_tombstone_event() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:no-op-delete:0001",
        DefinitionCommand::Create {
            definition: definition("no-op-delete", "No-op delete"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    let response = execute_definition_command(
        &conn,
        "legacy:delete:no-op-delete:0001",
        DefinitionCommand::LegacyDelete {
            automation_id: "no-op-delete".to_owned(),
        },
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(response.outcome, DefinitionCommandOutcome::Committed);
    assert_eq!(response.result.unwrap()["deleted"], false);
    assert!(response.event_ref.is_none());
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM automation_events
             WHERE stream_kind = 'automation' AND stream_id = 'no-op-delete'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1
    );
}

#[test]
fn legacy_replay_ignores_unknown_fields_in_request_identity() {
    let (_temp, conn) = temp_store();
    let mut with_extension = definition("legacy-replay", "Legacy replay");
    with_extension["legacyExtension"] = json!({ "ignored": true });

    let first = execute_definition_command(
        &conn,
        "legacy:create:legacy-replay:0001",
        DefinitionCommand::LegacyCreate {
            definition: with_extension,
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let replay = execute_definition_command(
        &conn,
        "legacy:create:legacy-replay:0001",
        DefinitionCommand::LegacyCreate {
            definition: definition("legacy-replay", "Legacy replay"),
        },
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(first.outcome, DefinitionCommandOutcome::Committed);
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Replayed);
    assert_eq!(replay.result, first.result);
    assert_eq!(adoption_count(&conn), 1);
}

#[test]
fn changed_request_with_same_key_is_rejected_as_replay_mismatch() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:daily:0002",
        DefinitionCommand::Create {
            definition: definition("daily", "Daily"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    let mismatch = execute_definition_command(
        &conn,
        "adopt:create:daily:0002",
        DefinitionCommand::Create {
            definition: definition("daily", "Changed"),
        },
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(mismatch.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        mismatch.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::AdoptionReplayMismatch)
    );
    assert_eq!(
        get_definition(&conn, "daily").unwrap().unwrap().name,
        "Daily"
    );
    assert_eq!(adoption_count(&conn), 1);
}

#[test]
fn matching_expected_revision_increments_exactly_once() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:daily:0003",
        DefinitionCommand::Create {
            definition: definition("daily", "Daily"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let command = DefinitionCommand::Revise {
        definition: definition("daily", "Revised"),
        expected_revision: Some(1),
    };

    let revised = execute_definition_command(
        &conn,
        "adopt:revise:daily:0002",
        command.clone(),
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let replay = execute_definition_command(
        &conn,
        "adopt:revise:daily:0002",
        command,
        "2026-09-03T09:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(revised.revision, Some(2));
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Replayed);
    let stored = get_definition(&conn, "daily").unwrap().unwrap();
    assert_eq!(stored.name, "Revised");
    assert_eq!(stored.revision, 2);
}

#[test]
fn backward_clock_revision_keeps_a_monotonic_effective_timestamp() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:clock-regression:0001",
        DefinitionCommand::Create {
            definition: definition("clock-regression", "Clock regression"),
        },
        "2026-09-03T12:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let mut revised = definition("clock-regression", "Clock regression revised");
    revised["rrule"] = json!("FREQ=DAILY;BYHOUR=11");

    let response = execute_definition_command(
        &conn,
        "adopt:revise:clock-regression:0002",
        DefinitionCommand::Revise {
            definition: revised,
            expected_revision: Some(1),
        },
        "2026-09-03T10:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(response.outcome, DefinitionCommandOutcome::Committed);
    let (updated_at, adoption_at): (String, String) = conn
        .query_row(
            "SELECT definition.updated_at, adoption.adopted_at
             FROM automation_definitions AS definition
             JOIN automation_command_adoptions AS adoption
               ON adoption.automation_id = definition.id
              AND adoption.revision = definition.revision
             WHERE definition.id = 'clock-regression'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(updated_at, "2026-09-03T12:00:00.000Z");
    assert_eq!(adoption_at, updated_at);
    let revised_event: Value = conn
        .query_row(
            "SELECT event_json
             FROM automation_events
             WHERE stream_kind = 'automation'
               AND stream_id = 'clock-regression'
               AND sequence = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .map(|event| serde_json::from_str(&event).unwrap())
        .unwrap();
    assert_eq!(revised_event["recordedAt"], updated_at);
    assert_eq!(revised_event["observedAt"], updated_at);
}

#[test]
fn revision_timestamp_does_not_precede_the_latest_historical_event() {
    let (_temp, conn) = temp_store();
    let body = definition("event-clock-regression", "Event clock regression");
    let definition: RoutineDefinition = RoutineDefinition::from_json(&body)
        .unwrap()
        .resolve_timezone_for_persistence()
        .unwrap();
    let definition_json = serde_json::to_string(&definition).unwrap();
    let digest =
        coven_cli::internal::contract::migration::definition_digest(&definition_json).unwrap();
    conn.execute(
        "INSERT INTO automation_definitions (
            id, name, status, definition_json, revision, definition_digest, lifecycle_state,
            tombstoned_at, authority_version, created_at, updated_at
         ) VALUES (
            'event-clock-regression', 'Event clock regression', 'PAUSED', ?1, 1, ?2,
            'paused', NULL, 1, '2026-09-03T10:00:00.000Z', '2026-09-03T10:00:00.000Z'
         )",
        params![definition_json, digest],
    )
    .unwrap();
    coven_cli::internal::contract::events::append_imported_definition_event(
        &conn,
        coven_cli::internal::contract::events::ImportedDefinitionEventInput {
            automation_id: "event-clock-regression",
            revision: 1,
            definition_digest: Some(&digest),
            lifecycle_state: "paused",
            imported_from: "legacy-coven-store",
            recorded_at: "2026-09-03T12:00:00.000Z",
            observed_at: "2026-09-03T10:00:00.000Z",
        },
    )
    .unwrap();
    coven_cli::internal::contract::events::append_migrated_definition_event(
        &conn,
        coven_cli::internal::contract::events::MigratedDefinitionEventInput {
            automation_id: "event-clock-regression",
            revision: 1,
            definition_digest: Some(&digest),
            lifecycle_state: "paused",
            migration: "pre-fix-clock-regression",
            recorded_at: "2026-09-03T10:00:00.000Z",
            observed_at: "2026-09-03T10:00:00.000Z",
        },
    )
    .unwrap();
    let mut revised = body;
    revised["name"] = json!("Event clock regression revised");

    execute_definition_command(
        &conn,
        "adopt:revise:event-clock-regression:0002",
        DefinitionCommand::Revise {
            definition: revised,
            expected_revision: Some(1),
        },
        "2026-09-03T11:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    let updated_at: String = conn
        .query_row(
            "SELECT updated_at FROM automation_definitions
             WHERE id = 'event-clock-regression'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(updated_at, "2026-09-03T12:00:00.000Z");
    let event: Value = conn
        .query_row(
            "SELECT event_json FROM automation_events
             WHERE stream_kind = 'automation'
               AND stream_id = 'event-clock-regression'
              AND sequence = 2",
            [],
            |row| row.get::<_, String>(0),
        )
        .map(|event| serde_json::from_str(&event).unwrap())
        .unwrap();
    assert_eq!(event["recordedAt"], updated_at);
}

#[test]
fn stale_expected_revision_rejects_without_mutation() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:daily:0004",
        DefinitionCommand::Create {
            definition: definition("daily", "Daily"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    let stale = execute_definition_command(
        &conn,
        "adopt:revise:daily:stale",
        DefinitionCommand::Revise {
            definition: definition("daily", "Should not land"),
            expected_revision: Some(7),
        },
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(stale.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        stale.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::RevisionConflict)
    );
    assert_eq!(stale.revision, Some(1));
    let stored = get_definition(&conn, "daily").unwrap().unwrap();
    assert_eq!(stored.name, "Daily");
    assert_eq!(stored.revision, 1);
}

#[test]
fn domain_validation_failure_is_persisted_as_rejected() {
    let (_temp, conn) = temp_store();
    let invalid = DefinitionCommand::Create {
        definition: definition("bad id!", "Invalid"),
    };

    let rejected = execute_definition_command(
        &conn,
        "adopt:create:invalid:0001",
        invalid.clone(),
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let replay = execute_definition_command(
        &conn,
        "adopt:create:invalid:0001",
        invalid,
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(rejected.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        rejected.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::ValidationFailed)
    );
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(replay.error, rejected.error);
    assert!(list_definitions(&conn).unwrap().is_empty());
    assert_eq!(adoption_count(&conn), 1);

    let changed = execute_definition_command(
        &conn,
        "adopt:create:invalid:0001",
        DefinitionCommand::Create {
            definition: definition("valid-now", "Corrected"),
        },
        "2026-09-03T09:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(changed.outcome, DefinitionCommandOutcome::Rejected);
    assert_eq!(
        changed.error.as_ref().map(ErrorEnvelope::code),
        Some(ErrorCode::AdoptionReplayMismatch)
    );
    assert!(list_definitions(&conn).unwrap().is_empty());
    assert_eq!(adoption_count(&conn), 1);
}

#[test]
fn delete_tombstones_the_definition_and_replays_without_erasing_history() {
    let (_temp, conn) = temp_store();
    execute_definition_command(
        &conn,
        "adopt:create:tombstone:0001",
        DefinitionCommand::Create {
            definition: definition("tombstone", "Retained"),
        },
        "2026-09-03T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let command = DefinitionCommand::Delete {
        automation_id: "tombstone".to_owned(),
        expected_revision: Some(1),
    };

    let deleted = execute_definition_command(
        &conn,
        "adopt:delete:tombstone:0002",
        command.clone(),
        "2026-09-03T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    let replay = execute_definition_command(
        &conn,
        "adopt:delete:tombstone:0002",
        command,
        "2026-09-03T09:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();

    assert_eq!(deleted.outcome, DefinitionCommandOutcome::Committed);
    assert_eq!(deleted.revision, Some(2));
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Replayed);
    assert!(get_definition(&conn, "tombstone").unwrap().is_none());
    let retained: (i64, String) = conn
        .query_row(
            "SELECT revision, tombstoned_at
             FROM automation_definitions
             WHERE id = 'tombstone'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(retained, (2, "2026-09-03T09:01:00.000Z".to_owned()));
    assert_eq!(adoption_count(&conn), 2);
}

fn last_definition_event(conn: &Connection, automation_id: &str) -> Value {
    let json: String = conn
        .query_row(
            "SELECT event_json FROM automation_events
             WHERE stream_kind = 'automation' AND stream_id = ?1
             ORDER BY sequence DESC LIMIT 1",
            [automation_id],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&json).unwrap()
}

fn stored_status(conn: &Connection, automation_id: &str) -> (String, String, u64, String) {
    let record = get_definition(conn, automation_id).unwrap().unwrap();
    let body: Value = serde_json::from_str(&record.definition_json).unwrap();
    (
        record.status,
        record.lifecycle_state,
        record.revision,
        body["status"].as_str().unwrap().to_owned(),
    )
}

fn activate(automation_id: &str, expected_revision: u64) -> DefinitionCommand {
    DefinitionCommand::Activate {
        automation_id: automation_id.to_owned(),
        expected_revision: Some(expected_revision),
        reason: None,
    }
}

fn pause(automation_id: &str, expected_revision: u64) -> DefinitionCommand {
    DefinitionCommand::Pause {
        automation_id: automation_id.to_owned(),
        expected_revision: Some(expected_revision),
        reason: Some("Holiday freeze.".to_owned()),
    }
}

fn create_paused(conn: &Connection, automation_id: &str) {
    let created = execute_definition_command(
        conn,
        &format!("adopt:create-{automation_id}"),
        DefinitionCommand::Create {
            definition: definition(automation_id, automation_id),
        },
        "2026-09-27T09:00:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(created.outcome, DefinitionCommandOutcome::Committed);
}

#[test]
fn activate_and_pause_commit_a_status_revision_with_one_lifecycle_event() {
    let (_temp, conn) = temp_store();
    create_paused(&conn, "switch");

    let activated = execute_definition_command(
        &conn,
        "adopt:activate-switch",
        activate("switch", 1),
        "2026-09-27T09:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(activated.outcome, DefinitionCommandOutcome::Committed);
    assert_eq!(activated.revision, Some(2));
    assert_eq!(
        stored_status(&conn, "switch"),
        (
            "ACTIVE".to_owned(),
            "active".to_owned(),
            2,
            "ACTIVE".to_owned()
        )
    );
    let event = last_definition_event(&conn, "switch");
    assert_eq!(event["kind"], "definition.activated");
    assert_eq!(event["payload"]["lifecycleState"], "active");
    assert_eq!(definition_event_count(&conn, "switch"), 2);

    let replay = execute_definition_command(
        &conn,
        "adopt:activate-switch",
        activate("switch", 1),
        "2026-09-27T09:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(replay.outcome, DefinitionCommandOutcome::Replayed);
    assert_eq!(replay.event_ref, activated.event_ref);
    assert_eq!(definition_event_count(&conn, "switch"), 2);

    let paused = execute_definition_command(
        &conn,
        "adopt:pause-switch",
        pause("switch", 2),
        "2026-09-27T09:03:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(paused.outcome, DefinitionCommandOutcome::Committed);
    assert_eq!(paused.result.unwrap()["reason"], "Holiday freeze.");
    assert_eq!(
        stored_status(&conn, "switch"),
        (
            "PAUSED".to_owned(),
            "paused".to_owned(),
            3,
            "PAUSED".to_owned()
        )
    );
    assert_eq!(
        last_definition_event(&conn, "switch")["kind"],
        "definition.paused"
    );
    assert_eq!(definition_event_count(&conn, "switch"), 3);
}

#[test]
fn status_transitions_refuse_without_writing_state_or_events() {
    let (_temp, conn) = temp_store();
    create_paused(&conn, "held");
    let refuse = |key: &str, command: DefinitionCommand, code: ErrorCode| {
        let before = (
            stored_status(&conn, "held"),
            definition_event_count(&conn, "held"),
        );
        let response = execute_definition_command(
            &conn,
            key,
            command,
            "2026-09-27T10:00:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap();
        assert_eq!(
            response.outcome,
            DefinitionCommandOutcome::Rejected,
            "{key}"
        );
        assert_eq!(response.error.unwrap().code(), code, "{key}");
        assert_eq!(
            (
                stored_status(&conn, "held"),
                definition_event_count(&conn, "held")
            ),
            before,
            "{key}"
        );
    };

    refuse(
        "adopt:stale",
        activate("held", 7),
        ErrorCode::RevisionConflict,
    );
    refuse(
        "adopt:pause-paused",
        pause("held", 1),
        ErrorCode::IllegalTransition,
    );
    refuse("adopt:missing", activate("absent", 1), ErrorCode::NotFound);

    let active = execute_definition_command(
        &conn,
        "adopt:activate-held",
        activate("held", 1),
        "2026-09-27T10:01:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(active.outcome, DefinitionCommandOutcome::Committed);
    refuse(
        "adopt:activate-active",
        activate("held", 2),
        ErrorCode::IllegalTransition,
    );
    // A retained key cannot be reused for the opposite transition.
    refuse(
        "adopt:activate-held",
        pause("held", 2),
        ErrorCode::AdoptionReplayMismatch,
    );

    let disabled = execute_definition_command(
        &conn,
        "adopt:disable-held",
        DefinitionCommand::Disable {
            automation_id: "held".to_owned(),
            expected_revision: Some(2),
            reason: None,
        },
        "2026-09-27T10:02:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(disabled.outcome, DefinitionCommandOutcome::Committed);
    // Disabled never reactivates directly; re-enable is a separate transition.
    refuse(
        "adopt:activate-disabled",
        activate("held", 3),
        ErrorCode::IllegalTransition,
    );
    refuse(
        "adopt:pause-disabled",
        pause("held", 3),
        ErrorCode::IllegalTransition,
    );

    let tombstoned = execute_definition_command(
        &conn,
        "adopt:tombstone-held",
        DefinitionCommand::Delete {
            automation_id: "held".to_owned(),
            expected_revision: Some(3),
        },
        "2026-09-27T10:03:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(tombstoned.outcome, DefinitionCommandOutcome::Committed);
    let response = execute_definition_command(
        &conn,
        "adopt:activate-tombstoned",
        activate("held", 4),
        "2026-09-27T10:04:00.000Z",
        CommandAuthority::OwnerLocal,
    )
    .unwrap();
    assert_eq!(response.error.unwrap().code(), ErrorCode::GoneTombstoned);
}

#[test]
fn revise_takes_an_invalid_definition_only_to_paused() {
    let (_temp, conn) = temp_store();
    create_paused(&conn, "broken");
    conn.execute(
        "UPDATE automation_definitions SET lifecycle_state = 'invalid' WHERE id = 'broken'",
        [],
    )
    .unwrap();
    let revise = |key: &str, status: &str| {
        let mut body = definition("broken", "broken");
        body["status"] = json!(status);
        execute_definition_command(
            &conn,
            key,
            DefinitionCommand::Revise {
                definition: body,
                expected_revision: Some(1),
            },
            "2026-09-28T11:00:00.000Z",
            CommandAuthority::OwnerLocal,
        )
        .unwrap()
    };
    let before = (
        stored_status(&conn, "broken"),
        definition_event_count(&conn, "broken"),
    );
    assert_eq!(before.0 .1, "invalid");

    let to_active = revise("adopt:revise:broken:active", "ACTIVE");
    assert_eq!(
        to_active.error.unwrap().code(),
        ErrorCode::IllegalTransition
    );
    assert_eq!(
        (
            stored_status(&conn, "broken"),
            definition_event_count(&conn, "broken")
        ),
        before
    );

    let to_paused = revise("adopt:revise:broken:paused", "PAUSED");
    assert_eq!(to_paused.outcome, DefinitionCommandOutcome::Committed);
    assert_eq!(
        stored_status(&conn, "broken"),
        (
            "PAUSED".to_owned(),
            "paused".to_owned(),
            2,
            "PAUSED".to_owned()
        )
    );
    assert_eq!(definition_event_count(&conn, "broken"), before.1 + 1);
}
