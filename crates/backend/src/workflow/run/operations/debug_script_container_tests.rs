//! Candidate presentation must merge identical fingerprints but retain distinct breakpoints.
use super::*;
use pretty_assertions::assert_eq;

/// Two physical suffix positions with identical candidate configuration display once and save
/// one exact workflow/node/fingerprint key. Editing the file invalidates those reviewed bytes.
#[test]
fn debug_candidate_deduplicates_container_breakpoints_and_rejects_stale_entry_bytes() {
    run_test(async {
        let temp = TempDir::new().unwrap();
        let backend = Backend::open(backend_paths(temp.path(), temp.path())).unwrap();
        let runs = backend.workflow_runs();
        let graph = json!({"nodes":[
            {"id":"start","data":{"kind":"start","inputVariables":[{"name":"items","valueType":"array[number]"}]}},
            {"id":"iter","data":{"kind":"iteration","iterationConfig":{"iteratorSelector":["start","items"],"collectSelector":["member","val"]}}},
            {"id":"member","parentId":"iter","data":{"kind":"script","scriptConfig":{"runtime":"javascript","source":{"kind":"workspaceFile","path":"task.js"},"outputs":[{"name":"val","valueType":"number"}]}}},
            {"id":"out","data":{"kind":"output"}}
        ],"edges":[{"source":"start","target":"iter"},{"source":"iter","target":"member"},{"source":"iter","target":"out"}]});
        let graph = json!({"schemaVersion":3,"graph":graph});
        let seeded = seeded_workflow(&temp, runs.pool_for_test(), &graph.to_string());
        set_workflow_origin(&temp, &seeded.workflow_id, WorkflowOrigin::Unknown);
        let file = temp.path().join("fixture-project").join("task.js");
        let code =
            "require('fs').writeFileSync(process.env.ORA_OUTPUT_FILE, JSON.stringify({val:1}));";
        std::fs::write(&file, code).unwrap();
        let run_id = runs
            .create(CreateWorkflowRunRequest {
                workspace_id: seeded.workspace_id,
                workflow_id: seeded.workflow_id.clone(),
                locale: WorkflowRunLocale::EnUs,
                snapshot_id: None,
                kickoff_input: None,
                name: None,
                inject_last_failure: None,
            })
            .unwrap()
            .run
            .id;
        runs.update_input(ora_contracts::UpdateWorkflowRunInputRequest {
            run_id: run_id.clone(),
            input: None,
            variables: [("items".into(), json!([1, 2, 3]))].into(),
        })
        .unwrap();
        let materials = |preview_id| {
            runs.preview_script_confirmation(PreviewWorkflowRunScriptConfirmationRequest {
                run_id: run_id.clone(),
                intent: None,
                snapshot_id: None,
                preview_id,
            })
            .unwrap()
        };
        let confirm = |preview_id, fingerprint| {
            runs.confirm_scripts(ConfirmWorkflowRunScriptsRequest {
                run_id: run_id.clone(),
                intent: None,
                snapshot_id: None,
                preview_id,
                confirmations: vec![WorkflowScriptNodeConfirmation {
                    node_id: "member".into(),
                    fingerprint,
                }],
            })
        };
        confirm(
            None,
            materials(None).scripts[0].fingerprint.clone().unwrap(),
        )
        .unwrap();
        runs.start(StartWorkflowRunRequest {
            run_id: run_id.clone(),
        })
        .unwrap();
        let fixture = ScriptDebugFixture {
            _temp: temp,
            backend,
            runs: runs.clone(),
            run_id: run_id.clone(),
            script_path: file.clone(),
        };
        assert_eq!(
            fixture.wait_for_terminal().await,
            WorkflowRunStatus::Succeeded
        );
        let db = rusqlite::Connection::open(fixture._temp.path().join("ora.sqlite3")).unwrap();
        let persisted: (i64, i64) = db.query_row(
            "SELECT json_extract(s.graph,'$.schemaVersion'), (
                SELECT COUNT(*) FROM workflow_debug_attempts a JOIN workflow_node_runs n ON n.id=a.node_run_id
                 WHERE n.run_id=r.id AND n.node_id='member' AND a.container_attempt IS NOT NULL
             ) FROM workflow_runs r JOIN workflow_snapshots s ON s.id=r.snapshot_id WHERE r.id=?1",
            [&run_id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(persisted, (3, 3));
        drop(db);
        let member = |index| {
            runs.get(GetWorkflowRunRequest {
                run_id: run_id.clone(),
            })
            .unwrap()
            .nodes
            .into_iter()
            .find(|node| node.node_id == "member" && node.iteration == Some(index))
            .unwrap()
            .id
        };
        let preview = |index, revision| {
            runs.debug_preview(PreviewWorkflowDebugRequest {
                run_id: run_id.clone(),
                selection: WorkflowDebugSelection::NodeRunId(member(index)),
                base_revision: revision,
                patch: vec![WorkflowDebugPatch::Replace {
                    path: "/scriptConfig/timeoutMs".into(),
                    value: json!(35_000),
                }],
            })
            .unwrap()
        };
        let later = preview(2, 0);
        let later_material = materials(Some(later.preview_id.clone()));
        let original_fp = later_material.scripts[0].fingerprint.clone().unwrap();
        assert_eq!(
            confirm(Some(later.preview_id.clone()), original_fp.clone())
                .unwrap()
                .confirmed_count,
            1
        );
        fixture
            .runs
            .debug_commit(fixture.commit_request(&later, "later"))
            .await
            .unwrap();
        assert_eq!(
            fixture.wait_for_terminal().await,
            WorkflowRunStatus::Succeeded
        );
        let earlier = preview(1, 1);
        let store = ora_db::workflow_debug::WorkflowDebugStore::new(runs.pool_for_test().clone());
        assert_eq!(
            store
                .effective_scripts_for_preview(&run_id, &earlier.preview_id)
                .unwrap()
                .len(),
            2
        );
        let candidate = materials(Some(earlier.preview_id.clone()));
        assert_eq!(candidate.scripts.len(), 1);
        let item = &candidate.scripts[0];
        assert_eq!(item.file_content.as_deref(), Some(code));
        assert_eq!(item.fingerprint.as_deref(), Some(original_fp.as_str()));
        assert!(item.confirmed);
        assert!(
            item.applicable_scope
                .as_deref()
                .is_some_and(|scope| scope.contains(','))
        );
        let changed_code = format!("// changed\n{code}");
        std::fs::write(&file, &changed_code).unwrap();
        assert_eq!(
            confirm(Some(earlier.preview_id.clone()), original_fp)
                .unwrap_err()
                .public_error()
                .code(),
            "workflow_script_origin_blocked"
        );
        let refreshed = materials(Some(earlier.preview_id.clone()));
        assert_eq!(refreshed.scripts.len(), 1);
        assert_eq!(
            refreshed.scripts[0].file_content.as_deref(),
            Some(changed_code.as_str())
        );
        assert!(!refreshed.scripts[0].confirmed);
        let new_fp = refreshed.scripts[0].fingerprint.clone().unwrap();
        assert_eq!(
            confirm(Some(earlier.preview_id), new_fp.clone())
                .unwrap()
                .confirmed_count,
            1
        );
        let conn = rusqlite::Connection::open(fixture._temp.path().join("ora.sqlite3")).unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM workflow_script_confirmations WHERE workflow_id=?1 AND node_id='member' AND fingerprint=?2", rusqlite::params![seeded.workflow_id,new_fp], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    });
}

/// Equivalent explicit defaults and whole-object replacements preserve the precise fingerprint
/// through candidate preview, accepted edit, and the attempt's historical replay.
#[test]
fn equivalent_script_defaults_and_working_dir_clear_keep_exact_fingerprint() {
    run_test(async {
        let fixture = start_confirmed_inline_script_run(WorkflowOrigin::FileImport).await;
        let original = fixture
            .runs
            .get(GetWorkflowRunRequest {
                run_id: fixture.run_id.clone(),
            })
            .unwrap()
            .nodes
            .into_iter()
            .find(|node| node.node_id == "s1")
            .unwrap()
            .id;
        let material = |preview_id| {
            fixture
                .runs
                .preview_script_confirmation(PreviewWorkflowRunScriptConfirmationRequest {
                    run_id: fixture.run_id.clone(),
                    intent: None,
                    snapshot_id: None,
                    preview_id,
                })
                .unwrap()
                .scripts
                .remove(0)
        };
        let before = material(None);
        let effective = fixture
            .runs
            .debug_attempt(ora_contracts::GetWorkflowDebugAttemptRequest {
                run_id: fixture.run_id.clone(),
                node_run_id: original.clone(),
            })
            .unwrap()
            .configuration
            .unwrap();
        let config = &effective["scriptConfig"];
        let preview = |patch| {
            fixture.runs.debug_preview(PreviewWorkflowDebugRequest {
                run_id: fixture.run_id.clone(),
                selection: WorkflowDebugSelection::NodeRunId(original.clone()),
                base_revision: 0,
                patch,
            })
        };
        for field in ["runtime", "source", "inputs", "timeoutMs", "retry", "env"] {
            let err = preview(vec![WorkflowDebugPatch::Replace {
                path: format!("/scriptConfig/{field}"),
                value: serde_json::Value::Null,
            }])
            .unwrap_err();
            assert_eq!(err.public_error().code(), "workflow_debug_patch_invalid");
        }
        let patch = [
            "runtime",
            "source",
            "inputs",
            "workingDir",
            "timeoutMs",
            "retry",
            "env",
        ]
        .into_iter()
        .map(|field| WorkflowDebugPatch::Replace {
            path: format!("/scriptConfig/{field}"),
            value: config[field].clone(),
        })
        .collect::<Vec<_>>();
        assert!(config["workingDir"].is_null());
        let accepted = preview(patch.clone()).unwrap();
        let candidate = material(Some(accepted.preview_id.clone()));
        assert_eq!(candidate.fingerprint, before.fingerprint);
        assert!(candidate.confirmed);
        fixture
            .runs
            .debug_commit(fixture.commit_request(&accepted, "defaults"))
            .await
            .unwrap();
        assert_eq!(
            fixture.wait_for_terminal().await,
            WorkflowRunStatus::Succeeded
        );
        let detail = fixture
            .runs
            .get(GetWorkflowRunRequest {
                run_id: fixture.run_id.clone(),
            })
            .unwrap();
        let new_attempt = detail
            .nodes
            .into_iter()
            .find(|node| node.node_id == "s1" && node.id != original)
            .unwrap();
        let replay = fixture
            .runs
            .debug_attempt(ora_contracts::GetWorkflowDebugAttemptRequest {
                run_id: fixture.run_id.clone(),
                node_run_id: new_attempt.id,
            })
            .unwrap();
        assert_eq!(replay.configuration.unwrap()["scriptConfig"], *config);
        let history = fixture
            .runs
            .debug_history(GetWorkflowDebugHistoryRequest {
                run_id: fixture.run_id.clone(),
            })
            .unwrap();
        assert_eq!(history.entries[0].patch, patch);
    });
}

/// A local workspace script is exempt from confirmation and runs at its original path.
#[test]
fn local_workspace_script_executes_original_entry_path() {
    run_test(async {
        let temp = TempDir::new().unwrap();
        let backend = Backend::open(backend_paths(temp.path(), temp.path())).unwrap();
        let runs = backend.workflow_runs();
        let graph = json!({"nodes":[
            {"id":"start","data":{"kind":"start"}},
            {"id":"local","data":{"kind":"script","scriptConfig":{"runtime":"javascript","source":{"kind":"workspaceFile","path":"task.js"},"outputs":[{"name":"val","valueType":"string"}]}}}
        ],"edges":[{"source":"start","target":"local"}]});
        let seeded = seeded_workflow(&temp, runs.pool_for_test(), &graph.to_string());
        let path = temp.path().join("fixture-project").join("task.js");
        std::fs::write(
            &path,
            r#"const path = require('path');
if (path.resolve(__filename) !== path.resolve(process.cwd(), 'task.js')) process.exit(42);
require('fs').writeFileSync(process.env.ORA_OUTPUT_FILE, JSON.stringify({val:'original-path'}));"#,
        )
        .unwrap();
        let run_id = runs
            .create(CreateWorkflowRunRequest {
                workspace_id: seeded.workspace_id,
                workflow_id: seeded.workflow_id,
                locale: WorkflowRunLocale::EnUs,
                snapshot_id: None,
                kickoff_input: None,
                name: None,
                inject_last_failure: None,
            })
            .unwrap()
            .run
            .id;
        let materials = runs
            .preview_script_confirmation(PreviewWorkflowRunScriptConfirmationRequest {
                run_id: run_id.clone(),
                intent: None,
                snapshot_id: None,
                preview_id: None,
            })
            .unwrap();
        assert!(!materials.requires_confirmation);
        assert!(materials.scripts.is_empty());
        runs.start(StartWorkflowRunRequest {
            run_id: run_id.clone(),
        })
        .unwrap();
        let fixture = ScriptDebugFixture {
            _temp: temp,
            backend,
            runs: runs.clone(),
            run_id: run_id.clone(),
            script_path: path,
        };
        assert_eq!(
            fixture.wait_for_terminal().await,
            WorkflowRunStatus::Succeeded
        );
        let detail = runs.get(GetWorkflowRunRequest { run_id }).unwrap();
        assert!(detail.nodes.iter().any(|node| {
            node.node_id == "local"
                && node
                    .output
                    .as_deref()
                    .is_some_and(|output| output.contains("original-path"))
        }));
    });
}
