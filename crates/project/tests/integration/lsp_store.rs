use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use collections::{HashMap, HashSet};
use fs::{FakeFs, Fs};
use futures::{FutureExt, StreamExt};
use gpui::{Entity, TestAppContext, UpdateGlobal as _};
use language::{
    Buffer, Capability, CodeLabel, DiagnosticSourceKind, FakeLspAdapter, HighlightId, Language,
    LanguageConfig, LanguageMatcher, LocalFile, OffsetRangeExt as _, Point, PointUtf16, json_lang,
    rust_lang,
};
use lsp::{LanguageServerId, LanguageServerName, LanguageServerSelector, Uri};
use parking_lot::Mutex;
use project::{
    DiagnosticSummary, Event, Project, WorktreeId,
    lsp_store::{
        log_store::{TestRpcLogHeaderState, TestRpcRequestTracker},
        *,
    },
};
use rpc::proto;
use serde_json::json;
use settings::{ScanSymlinksSetting, SettingsStore};
use unindent::Unindent;
use util::{path, rel_path::rel_path};

use crate::init_test;

#[gpui::test]
async fn test_diagnostic_batches_skip_paths_without_worktrees(cx: &mut TestAppContext) {
    init_test(cx);

    for skipped_index in 0..=2 {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), json!({ "a.rs": "one", "b.rs": "two" }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/dir"))], cx).await;
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        let buffer_a = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/dir/a.rs"), cx)
            })
            .await
            .unwrap();
        let worktree_id =
            buffer_a.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));
        let server_id = LanguageServerId(0);

        for message in [Some("error"), None] {
            cx.run_until_parked();
            project.read_with(cx, |project, cx| {
                assert_eq!(
                    project.get_open_buffer(&(worktree_id, rel_path("b.rs")).into(), cx),
                    None
                );
            });
            let mut events = cx.events(&project);
            let mut paths = vec![path!("/dir/a.rs"), path!("/dir/b.rs")];
            paths.insert(skipped_index, path!("/outside.rs"));
            let updates = paths
                .into_iter()
                .map(|path| DocumentDiagnosticsUpdate {
                    diagnostics: lsp::PublishDiagnosticsParams {
                        uri: Uri::from_file_path(path).unwrap(),
                        version: None,
                        diagnostics: message
                            .into_iter()
                            .map(|message| lsp::Diagnostic {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 3),
                                ),
                                severity: Some(lsp::DiagnosticSeverity::ERROR),
                                message: lsp::DiagnosticMessage::from(message),
                                ..lsp::Diagnostic::default()
                            })
                            .collect(),
                    },
                    result_id: None,
                    registration_id: None,
                    server_id,
                    disk_based_sources: Cow::Borrowed(&[]),
                })
                .collect();
            lsp_store.update(cx, |lsp_store, cx| {
                lsp_store
                    .merge_lsp_diagnostics(
                        DiagnosticSourceKind::Pushed,
                        updates,
                        |_, _, _| false,
                        cx,
                    )
                    .unwrap();
            });
            cx.run_until_parked();

            project.read_with(cx, |project, cx| {
                assert_eq!(
                    project.diagnostic_summary(false, cx),
                    DiagnosticSummary {
                        error_count: if message.is_some() { 2 } else { 0 },
                        warning_count: 0,
                    },
                    "skipped update at index {skipped_index}, message {message:?}"
                );
            });
            let diagnostic_events = std::iter::from_fn(|| events.next().now_or_never().flatten())
                .filter_map(|event| match event {
                    Event::DiagnosticsUpdated {
                        language_server_id,
                        paths,
                    } => Some((language_server_id, paths)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                diagnostic_events,
                vec![(
                    server_id,
                    vec![
                        (worktree_id, rel_path("a.rs")).into(),
                        (worktree_id, rel_path("b.rs")).into(),
                    ],
                )],
                "skipped update at index {skipped_index}, message {message:?}"
            );

            let buffer_b = project
                .update(cx, |project, cx| {
                    project.open_local_buffer(path!("/dir/b.rs"), cx)
                })
                .await
                .unwrap();
            for buffer in [&buffer_a, &buffer_b] {
                buffer.read_with(cx, |buffer, _| {
                    assert_eq!(
                        buffer
                            .buffer_diagnostics(Some(server_id))
                            .iter()
                            .map(|entry| entry.diagnostic.message.to_string())
                            .collect::<Vec<_>>(),
                        message.into_iter().collect::<Vec<_>>()
                    );
                });
            }
        }
    }
}

#[gpui::test]
async fn test_removing_invisible_worktree_cleans_reused_lsp_bookkeeping(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/the-root"), json!({ "main.rs": "fn main() {}" }))
        .await;
    fs.insert_tree(
        path!("/the-registry"),
        json!({ "dep": { "src": { "dep.rs": "pub fn dep() {}" } } }),
    )
    .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (_visible_buffer, _visible_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    let server_id = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .next()
            .unwrap()
            .0
    });
    let external_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/the-registry/dep/src/dep.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let invisible_worktree_id =
        external_buffer.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));
    project.read_with(cx, |project, cx| {
        let worktree = project.worktree_for_id(invisible_worktree_id, cx).unwrap();
        assert!(!worktree.read(cx).is_visible());
        assert!(
            project
                .lsp_store()
                .read(cx)
                .has_language_server_seed_for_worktree(invisible_worktree_id)
        );
    });

    project.update(cx, |project, cx| {
        project.remove_worktree(invisible_worktree_id, cx);
    });
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        let lsp_store = project.lsp_store();
        let lsp_store = lsp_store.read(cx);
        assert!(
            lsp_store
                .language_server_statuses()
                .any(|(status_server_id, _)| status_server_id == server_id)
        );
        assert!(!lsp_store.has_language_server_seed_for_worktree(invisible_worktree_id));
    });
}

#[gpui::test]
async fn test_open_buffer_via_lsp_case_variant_no_duplicate(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.set_case_sensitive(false);
    fs.insert_tree(
        path!("/root"),
        json!({ "src": { "main.rs": "fn main() {}" } }),
    )
    .await;

    let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/src/main.rs"), cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    let server_id = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .next()
            .unwrap()
            .0
    });

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/root/SRC/main.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap();
        let entries: Vec<_> = worktree
            .read(cx)
            .snapshot()
            .entries(true, 0)
            .map(|entry| entry.path.as_unix_str().to_string())
            .collect();
        assert_eq!(entries, vec!["", "src", "src/main.rs"]);
    });
}

#[gpui::test]
async fn test_open_buffer_via_lsp_loads_deno_virtual_documents(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "main.ts": "stat();" }))
        .await;

    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "TypeScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["ts".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        },
        None,
    )));
    let mut fake_servers =
        language_registry.register_fake_lsp("TypeScript", FakeLspAdapter::default());

    let (main_buffer, _main_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.ts"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_servers.next().await.unwrap();
    cx.run_until_parked();

    let adapter_uri: Uri = "deno:/https/jsr.io/%40kjanat/dreamcli/4.1.0/src/runtime/adapter.ts"
        .parse()
        .unwrap();
    let requested_uris = Arc::new(Mutex::new(Vec::new()));
    fake_server.set_request_handler::<deno_ext::VirtualTextDocument, _, _>({
        let requested_uris = requested_uris.clone();
        let adapter_uri = adapter_uri.clone();
        move |params, _| {
            requested_uris.lock().push(params.text_document.uri.clone());
            let text = (params.text_document.uri == adapter_uri)
                .then(|| "export function stat() {}\r\n".to_string());
            async move { Ok(text) }
        }
    });
    let server_id = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .next()
            .unwrap()
            .0
    });

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(adapter_uri.clone(), server_id, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    buffer.read_with(cx, |buffer, cx| {
        assert_eq!(buffer.text(), "export function stat() {}\n");
        assert_eq!(buffer.capability(), Capability::ReadOnly);
        assert_eq!(
            buffer.language().map(|language| language.name()),
            Some("TypeScript".into())
        );
        let file = buffer.file().unwrap();
        assert_eq!(file.file_name(cx), "adapter.ts");
        assert_eq!(
            file.full_path(cx),
            PathBuf::from("deno:/https/jsr.io/@kjanat/dreamcli/4.1.0/src/runtime/adapter.ts")
        );
        assert_eq!(
            deno_ext::VirtualDocumentFile::from_dyn(buffer.file()).map(|file| file.uri()),
            Some(&adapter_uri)
        );
    });
    project.read_with(cx, |project, cx| {
        assert_eq!(project.worktrees(cx).count(), 1);
    });

    let reopened = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(adapter_uri.clone(), server_id, cx)
        })
        .await
        .unwrap();
    assert_eq!(reopened, buffer);
    assert_eq!(*requested_uris.lock(), vec![adapter_uri.clone()]);

    let missing_uri: Uri = "deno:/asset/missing.d.ts".parse().unwrap();
    let error = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(missing_uri.clone(), server_id, cx)
        })
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("has no document for deno:/asset/missing.d.ts"),
        "unexpected error: {error:#}"
    );
    project.read_with(cx, |project, cx| {
        assert_eq!(project.worktrees(cx).count(), 1);
    });

    let capabilities = |cx: &mut TestAppContext| {
        [&main_buffer, &buffer].map(|buffer| buffer.read_with(cx, |buffer, _| buffer.capability()))
    };
    project.update(cx, |project, cx| {
        project.mark_as_collab_for_testing();
        project.set_role(proto::ChannelRole::Guest, cx);
    });
    assert_eq!(
        capabilities(cx),
        [Capability::ReadOnly, Capability::ReadOnly]
    );
    project.update(cx, |project, cx| {
        project.set_role(proto::ChannelRole::Member, cx)
    });
    assert_eq!(
        capabilities(cx),
        [Capability::ReadWrite, Capability::ReadOnly]
    );
}

#[gpui::test]
async fn test_deno_virtual_documents_are_opened_in_their_server(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "main.ts": "stat();" }))
        .await;

    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "TypeScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["ts".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        },
        None,
    )));
    let adapter_uri: Uri = "deno:/https/jsr.io/%40kjanat/dreamcli/4.1.0/src/runtime/adapter.ts"
        .parse()
        .unwrap();
    let lib_uri: Uri = "deno:/asset/lib.deno.ns.d.ts".parse().unwrap();
    let script_uri: Uri = "deno:/asset/script.mjs".parse().unwrap();
    let mut fake_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            initializer: Some(Box::new({
                let adapter_uri = adapter_uri.clone();
                let lib_uri = lib_uri.clone();
                let script_uri = script_uri.clone();
                move |fake_server| {
                    let adapter_uri = adapter_uri.clone();
                    let lib_uri = lib_uri.clone();
                    let script_uri = script_uri.clone();
                    fake_server.set_request_handler::<deno_ext::VirtualTextDocument, _, _>(
                        move |params, _| {
                            let uri = params.text_document.uri;
                            let text = if uri == adapter_uri {
                                Some("export function stat() {}\n".to_string())
                            } else if uri == lib_uri {
                                Some("declare namespace Deno {}\n".to_string())
                            } else if uri == script_uri {
                                Some("export {};\n".to_string())
                            } else {
                                None
                            };
                            async move { Ok(text) }
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );

    let (main_buffer, _main_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.ts"), cx)
        })
        .await
        .unwrap();
    let mut fake_server = fake_servers.next().await.unwrap();
    let main_opened = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    assert_eq!(
        main_opened.text_document.uri,
        Uri::from_file_path(path!("/root/main.ts")).unwrap()
    );

    let server_id = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .next()
            .unwrap()
            .0
    });

    let adapter = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(adapter_uri.clone(), server_id, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let adapter_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&adapter, cx)
    });
    let adapter_opened = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    assert_eq!(
        adapter_opened.text_document,
        lsp::TextDocumentItem::new(
            adapter_uri.clone(),
            "typescript".to_string(),
            0,
            "export function stat() {}\n".to_string(),
        )
    );

    fake_server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: adapter_uri.clone(),
        version: None,
        diagnostics: vec![lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 16), lsp::Position::new(0, 20)),
            severity: Some(lsp::DiagnosticSeverity::WARNING),
            message: lsp::DiagnosticMessage::from("stat is deprecated"),
            ..lsp::Diagnostic::default()
        }],
    });
    cx.run_until_parked();
    adapter.read_with(cx, |adapter, _| {
        assert_eq!(
            adapter
                .buffer_diagnostics(Some(server_id))
                .iter()
                .map(|entry| entry.diagnostic.message.to_string())
                .collect::<Vec<_>>(),
            ["stat is deprecated"]
        );
    });

    let pulled_diagnostic = lsp::Diagnostic {
        range: lsp::Range::new(lsp::Position::new(0, 7), lsp::Position::new(0, 15)),
        severity: Some(lsp::DiagnosticSeverity::WARNING),
        message: lsp::DiagnosticMessage::from("stat is unused"),
        ..lsp::Diagnostic::default()
    };
    fake_server.set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>({
        let pulled_diagnostic = pulled_diagnostic.clone();
        move |_, _| {
            let pulled_diagnostic = pulled_diagnostic.clone();
            async move {
                Ok(lsp::DocumentDiagnosticReportResult::Report(
                    lsp::DocumentDiagnosticReport::Full(lsp::RelatedFullDocumentDiagnosticReport {
                        related_documents: None,
                        full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport {
                            result_id: None,
                            items: vec![pulled_diagnostic],
                        },
                    }),
                ))
            }
        }
    });
    fake_server
        .request::<lsp::request::RegisterCapability>(
            lsp::RegistrationParams {
                registrations: vec![lsp::Registration {
                    id: "deno-pull".to_string(),
                    method: "textDocument/diagnostic".to_string(),
                    register_options: serde_json::to_value(
                        lsp::DiagnosticServerCapabilities::Options(lsp::DiagnosticOptions {
                            identifier: Some("deno-pull".to_string()),
                            ..lsp::DiagnosticOptions::default()
                        }),
                    )
                    .ok(),
                }],
            },
            lsp::DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.run_until_parked();
    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |lsp_store, cx| {
            lsp_store
                .merge_lsp_diagnostics(
                    DiagnosticSourceKind::Pulled,
                    vec![DocumentDiagnosticsUpdate {
                        diagnostics: lsp::PublishDiagnosticsParams {
                            uri: adapter_uri.clone(),
                            diagnostics: vec![pulled_diagnostic],
                            version: None,
                        },
                        result_id: None,
                        registration_id: Some("deno-pull".into()),
                        server_id,
                        disk_based_sources: Cow::Borrowed(&[]),
                    }],
                    |_, diagnostic, _| diagnostic.source_kind != DiagnosticSourceKind::Pulled,
                    cx,
                )
                .unwrap();
        })
    });
    cx.run_until_parked();
    let adapter_diagnostics = |cx: &mut TestAppContext| {
        adapter.read_with(cx, |adapter, _| {
            let mut messages = adapter
                .buffer_diagnostics(Some(server_id))
                .iter()
                .map(|entry| entry.diagnostic.message.to_string())
                .collect::<Vec<_>>();
            messages.sort();
            messages
        })
    };
    assert_eq!(
        adapter_diagnostics(cx),
        ["stat is deprecated", "stat is unused"]
    );
    fake_server
        .request::<lsp::request::UnregisterCapability>(
            lsp::UnregistrationParams {
                unregisterations: vec![lsp::Unregistration {
                    id: "deno-pull".to_string(),
                    method: "textDocument/diagnostic".to_string(),
                }],
            },
            lsp::DEFAULT_LSP_REQUEST_TIMEOUT,
        )
        .await
        .into_response()
        .unwrap();
    cx.run_until_parked();
    assert_eq!(adapter_diagnostics(cx), ["stat is deprecated"]);

    fake_server.set_request_handler::<lsp::request::HoverRequest, _, _>({
        let adapter_uri = adapter_uri.clone();
        move |params, _| {
            assert_eq!(
                params.text_document_position_params.text_document.uri,
                adapter_uri
            );
            async move {
                Ok(Some(lsp::Hover {
                    contents: lsp::HoverContents::Scalar(lsp::MarkedString::String(
                        "Returns file information".to_string(),
                    )),
                    range: None,
                }))
            }
        }
    });
    let hovers = project
        .update(cx, |project, cx| {
            project.hover(&adapter, PointUtf16::new(0, 17), cx)
        })
        .await
        .unwrap();
    assert_eq!(
        hovers
            .iter()
            .flat_map(|hover| hover.contents.iter().map(|block| block.text.as_str()))
            .collect::<Vec<_>>(),
        ["Returns file information"]
    );

    fake_server.set_request_handler::<lsp::request::GotoDefinition, _, _>({
        let adapter_uri = adapter_uri.clone();
        let lib_uri = lib_uri.clone();
        move |params, _| {
            assert_eq!(
                params.text_document_position_params.text_document.uri,
                adapter_uri
            );
            let lib_uri = lib_uri.clone();
            async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(
                    lsp::Location::new(
                        lib_uri,
                        lsp::Range::new(lsp::Position::new(0, 18), lsp::Position::new(0, 22)),
                    ),
                )))
            }
        }
    });
    let definitions = project
        .update(cx, |project, cx| {
            project.definitions(&adapter, PointUtf16::new(0, 17), cx)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(definitions.len(), 1);
    let target = &definitions[0].target;
    target.buffer.read_with(cx, |lib, cx| {
        assert_eq!(lib.text(), "declare namespace Deno {}\n");
        assert_eq!(
            lib.file().unwrap().full_path(cx),
            PathBuf::from("deno:/asset/lib.deno.ns.d.ts")
        );
        assert_eq!(
            target.range.to_point(lib),
            Point::new(0, 18)..Point::new(0, 22)
        );
    });

    let script = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(script_uri.clone(), server_id, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    script.read_with(cx, |script, _| assert!(script.language().is_none()));
    let _script_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&script, cx)
    });
    let javascript = Arc::new(Language::new(
        LanguageConfig {
            name: "JavaScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["mjs".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        },
        None,
    ));
    language_registry.add(javascript.clone());
    let script_opened = fake_server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    assert_eq!(
        script_opened.text_document,
        lsp::TextDocumentItem::new(
            script_uri.clone(),
            "javascript".to_string(),
            0,
            "export {};\n".to_string(),
        )
    );

    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(
            vec![main_buffer.clone()],
            HashSet::default(),
            true,
            cx,
        )
    });
    let mut restarted_server = fake_servers.next().await.unwrap();
    let mut reopened_uris = Vec::new();
    while !reopened_uris.contains(&adapter_uri) {
        reopened_uris.push(
            restarted_server
                .receive_notification::<lsp::notification::DidOpenTextDocument>()
                .await
                .text_document
                .uri,
        );
    }

    project.update(cx, |project, cx| {
        project.set_language_for_buffer(&adapter, javascript, cx)
    });
    let retyped_closed = restarted_server
        .receive_notification::<lsp::notification::DidCloseTextDocument>()
        .await;
    assert_eq!(retyped_closed.text_document.uri, adapter_uri);
    let retyped_opened = loop {
        let opened = restarted_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await;
        if opened.text_document.uri == adapter_uri {
            break opened;
        }
    };
    assert_eq!(retyped_opened.text_document.language_id, "javascript");

    cx.update(|cx| {
        SettingsStore::update_global(cx, |settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings.project.lsp.0.insert(
                    "the-fake-language-server".into(),
                    settings::LspSettings {
                        initialization_options: Some(json!({ "reconfigured": true })),
                        ..Default::default()
                    },
                );
            });
        })
    });
    let mut reconfigured_server = fake_servers.next().await.unwrap();
    loop {
        let opened = reconfigured_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await;
        if opened.text_document.uri == adapter_uri {
            break;
        }
    }

    cx.update(|_| drop(adapter_handle));
    let adapter_closed = reconfigured_server
        .receive_notification::<lsp::notification::DidCloseTextDocument>()
        .await;
    assert_eq!(adapter_closed.text_document.uri, adapter_uri);
}

#[gpui::test]
async fn test_deno_virtual_documents_are_scoped_to_their_server(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/one"), json!({ "main.ts": "stat();" }))
        .await;
    fs.insert_tree(path!("/two"), json!({ "main.ts": "stat();" }))
        .await;

    let project = Project::test(fs, [path!("/one").as_ref(), path!("/two").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "TypeScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["ts".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        },
        None,
    )));
    let mut fake_servers =
        language_registry.register_fake_lsp("TypeScript", FakeLspAdapter::default());

    let adapter_uri: Uri = "deno:/https/jsr.io/%40kjanat/dreamcli/4.1.0/src/runtime/adapter.ts"
        .parse()
        .unwrap();
    let mut handles = Vec::new();
    let mut running_servers = Vec::new();
    for (root, text) in [
        (path!("/one/main.ts"), "export const project = 1;\n"),
        (path!("/two/main.ts"), "export const project = 2;\n"),
    ] {
        handles.push(
            project
                .update(cx, |project, cx| {
                    project.open_local_buffer_with_lsp(root, cx)
                })
                .await
                .unwrap(),
        );
        let fake_server = fake_servers.next().await.unwrap();
        fake_server.set_request_handler::<deno_ext::VirtualTextDocument, _, _>(
            move |_, _| async move { Ok(Some(text.to_string())) },
        );
        running_servers.push(fake_server);
    }
    cx.run_until_parked();
    let server_ids = running_servers
        .iter()
        .map(|fake_server| fake_server.server.server_id())
        .collect::<Vec<_>>();

    let mut buffers = Vec::new();
    for server_id in &server_ids {
        buffers.push(
            project
                .update(cx, |project, cx| {
                    project.open_local_buffer_via_lsp(adapter_uri.clone(), *server_id, cx)
                })
                .await
                .unwrap(),
        );
    }
    assert_ne!(buffers[0], buffers[1]);
    assert_eq!(
        buffers
            .iter()
            .map(|buffer| buffer.read_with(cx, |buffer, _| buffer.text()))
            .collect::<Vec<_>>(),
        ["export const project = 1;\n", "export const project = 2;\n"]
    );

    let reopened = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(adapter_uri.clone(), server_ids[0], cx)
        })
        .await
        .unwrap();
    assert_eq!(reopened, buffers[0]);
}

#[gpui::test]
async fn test_registry_reload_reopens_deno_virtual_documents(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "main.ts": "stat();" }))
        .await;

    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.register_test_language(LanguageConfig {
        name: "TypeScript".into(),
        matcher: Arc::new(LanguageMatcher {
            path_suffixes: vec!["ts".into()],
            ..LanguageMatcher::default()
        }),
        ..LanguageConfig::default()
    });
    let mut fake_servers =
        language_registry.register_fake_lsp("TypeScript", FakeLspAdapter::default());

    let (_main_buffer, _main_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.ts"), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let mut fake_server = fake_servers.next().await.unwrap();
    fake_server.set_request_handler::<deno_ext::VirtualTextDocument, _, _>(|_, _| async move {
        Ok(Some("declare namespace Deno {}\n".to_string()))
    });

    let lib_uri: Uri = "deno:/asset/lib.deno.ns.d.ts".parse().unwrap();
    let lib = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(lib_uri.clone(), fake_server.server.server_id(), cx)
        })
        .await
        .unwrap();
    let _lib_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&lib, cx)
    });
    cx.run_until_parked();
    loop {
        let opened = fake_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await;
        if opened.text_document.uri == lib_uri {
            break;
        }
    }

    language_registry.reload();
    cx.run_until_parked();

    loop {
        let closed = fake_server
            .receive_notification::<lsp::notification::DidCloseTextDocument>()
            .await;
        if closed.text_document.uri == lib_uri {
            break;
        }
    }
    let reopened = loop {
        let opened = fake_server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await;
        if opened.text_document.uri == lib_uri {
            break opened;
        }
    };
    assert_eq!(
        reopened.text_document,
        lsp::TextDocumentItem::new(
            lib_uri,
            "typescript".to_string(),
            0,
            "declare namespace Deno {}\n".to_string(),
        )
    );
    lib.read_with(cx, |lib, _| {
        assert_eq!(
            lib.language().map(|language| language.name()),
            Some("TypeScript".into())
        );
    });
}

#[gpui::test]
async fn test_deno_virtual_documents_keep_their_server_without_source_files(
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "main.ts": "stat();" }))
        .await;

    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "TypeScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["ts".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        },
        None,
    )));
    let mut fake_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            initializer: Some(Box::new(|fake_server| {
                let server_id = fake_server.server.server_id();
                fake_server.set_request_handler::<deno_ext::VirtualTextDocument, _, _>(
                    move |_, _| async move {
                        Ok(Some(format!("declare const server: {};\n", server_id.0)))
                    },
                );
            })),
            ..FakeLspAdapter::default()
        },
    );

    let (_main_buffer, main_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.ts"), cx)
        })
        .await
        .unwrap();
    let mut fake_server = fake_servers.next().await.unwrap();
    let server_id = fake_server.server.server_id();
    cx.run_until_parked();

    let lib_uri: Uri = "deno:/asset/lib.deno.ns.d.ts".parse().unwrap();
    let lib = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(lib_uri.clone(), server_id, cx)
        })
        .await
        .unwrap();
    let _lib_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&lib, cx)
    });
    cx.run_until_parked();

    cx.update(|_| drop(main_handle));
    let main_closed = fake_server
        .receive_notification::<lsp::notification::DidCloseTextDocument>()
        .await;
    assert_eq!(
        main_closed.text_document.uri,
        Uri::from_file_path(path!("/root/main.ts")).unwrap()
    );

    let lib_servers = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                lib.update(cx, |lib, cx| {
                    lsp_store
                        .running_language_servers_for_local_buffer(lib, cx)
                        .map(|(_, server)| server.server_id())
                        .collect::<Vec<_>>()
                })
            })
        })
    };
    let update_lsp_settings = |settings: settings::LspSettings, cx: &mut TestAppContext| {
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |user_settings| {
                    user_settings
                        .project
                        .lsp
                        .0
                        .insert("the-fake-language-server".into(), settings);
                });
            })
        });
        cx.run_until_parked();
    };

    update_lsp_settings(
        settings::LspSettings {
            settings: Some(json!({ "lint": true })),
            ..Default::default()
        },
        cx,
    );
    assert_eq!(lib_servers(cx), [server_id]);
    assert!(fake_servers.next().now_or_never().is_none());

    update_lsp_settings(
        settings::LspSettings {
            initialization_options: Some(json!({ "reconfigured": true })),
            ..Default::default()
        },
        cx,
    );
    let mut replacement = fake_servers.next().await.unwrap();
    let replacement_id = replacement.server.server_id();
    let replacement_text = format!("declare const server: {};\n", replacement_id.0);
    let lib_opened = loop {
        let opened = replacement
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await;
        if opened.text_document.uri == lib_uri {
            break opened;
        }
    };
    assert_eq!(lib_opened.text_document.text, replacement_text);
    assert_eq!(lib.read_with(cx, |lib, _| lib.text()), replacement_text);
    assert_eq!(lib_servers(cx), [replacement_id]);
}

#[gpui::test]
async fn test_deno_virtual_documents_restart_their_server_without_source_files(
    cx: &mut TestAppContext,
) {
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::atomic::{AtomicUsize, Ordering},
    };

    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "main.ts": "stat();" }))
        .await;

    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "TypeScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["ts".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        },
        None,
    )));
    let starts = Arc::new(AtomicUsize::new(0));
    let mut fake_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            initializer: Some(Box::new({
                let starts = starts.clone();
                move |fake_server| {
                    let server_id = fake_server.server.server_id();
                    let has_document = starts.fetch_add(1, Ordering::SeqCst) != 1;
                    fake_server.set_request_handler::<deno_ext::VirtualTextDocument, _, _>(
                        move |_, _| async move {
                            Ok(has_document
                                .then(|| format!("declare const server: {};\n", server_id.0)))
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );

    let (main_buffer, main_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.ts"), cx)
        })
        .await
        .unwrap();
    let mut fake_server = fake_servers.next().await.unwrap();
    let server_id = fake_server.server.server_id();
    cx.run_until_parked();

    let lib_uri: Uri = "deno:/asset/lib.deno.ns.d.ts".parse().unwrap();
    let lib = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(lib_uri.clone(), server_id, cx)
        })
        .await
        .unwrap();
    let _lib_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&lib, cx)
    });
    cx.run_until_parked();

    cx.update(|_| drop(main_handle));
    fake_server
        .receive_notification::<lsp::notification::DidCloseTextDocument>()
        .await;
    cx.update(|_| drop(main_buffer));
    cx.run_until_parked();

    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let notifications = Rc::new(RefCell::new(Vec::new()));
    let _subscription = cx.update(|cx| {
        let notifications = notifications.clone();
        cx.subscribe(&lsp_store, move |_, event, _| {
            if let LspStoreEvent::Notification(message) = event {
                notifications.borrow_mut().push(message.clone());
            }
        })
    });
    let lib_servers = |cx: &mut TestAppContext| {
        lsp_store.update(cx, |lsp_store, cx| {
            lib.update(cx, |lib, cx| {
                lsp_store
                    .running_language_servers_for_local_buffer(lib, cx)
                    .map(|(_, server)| server.server_id())
                    .collect::<Vec<_>>()
            })
        })
    };
    let server_text = |server: &lsp::FakeLanguageServer| {
        format!("declare const server: {};\n", server.server.server_id().0)
    };
    let expect_lib_opened = async |server: &mut lsp::FakeLanguageServer| {
        let opened = server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await;
        assert_eq!(opened.text_document.uri, lib_uri);
        assert_eq!(opened.text_document.text, server_text(server));
    };

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.restart_all_language_servers(cx)
    });
    let _failed = fake_servers.next().await.unwrap();
    cx.run_until_parked();
    assert_eq!(
        *notifications.borrow(),
        [format!(
            "the-fake-language-server has no document for {lib_uri}. \
             Restart the-fake-language-server to load it again."
        )]
    );
    assert_eq!(
        lib.read_with(cx, |lib, _| lib.text()),
        server_text(&fake_server)
    );

    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.restart_all_language_servers(cx)
    });
    let mut restarted = fake_servers.next().await.unwrap();
    expect_lib_opened(&mut restarted).await;
    cx.run_until_parked();
    assert_eq!(
        lib.read_with(cx, |lib, _| lib.text()),
        server_text(&restarted)
    );
    assert_eq!(lib_servers(cx), [restarted.server.server_id()]);

    project.update(cx, |project, cx| {
        project.stop_language_servers_for_buffers(vec![lib.clone()], HashSet::default(), cx)
    });
    cx.run_until_parked();
    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(
            vec![lib.clone()],
            HashSet::default(),
            false,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(fake_servers.next().now_or_never().is_none());
    assert!(lib_servers(cx).is_empty());

    project.update(cx, |project, cx| {
        project.restart_language_servers_for_buffers(
            vec![lib.clone()],
            HashSet::default(),
            true,
            cx,
        )
    });
    let mut started = fake_servers.next().await.unwrap();
    expect_lib_opened(&mut started).await;
    cx.run_until_parked();
    assert_eq!(lib_servers(cx), [started.server.server_id()]);

    lsp_store
        .update(cx, |lsp_store, cx| lsp_store.suspend_language_servers(cx))
        .await
        .unwrap();
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |user_settings| {
                user_settings.project.lsp.0.insert(
                    "the-fake-language-server".into(),
                    settings::LspSettings {
                        initialization_options: Some(json!({ "reconfigured": true })),
                        ..Default::default()
                    },
                );
            });
        })
    });
    cx.run_until_parked();
    lsp_store
        .update(cx, |lsp_store, cx| lsp_store.resume_language_servers(cx))
        .await
        .unwrap();
    let mut resumed = fake_servers.next().await.unwrap();
    expect_lib_opened(&mut resumed).await;
    cx.run_until_parked();
    assert_eq!(
        lib.read_with(cx, |lib, _| lib.text()),
        server_text(&resumed)
    );
    assert_eq!(lib_servers(cx), [resumed.server.server_id()]);
    assert_eq!(notifications.borrow().len(), 1);
}

#[gpui::test]
async fn test_deno_virtual_documents_keep_only_their_own_server(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/root"), json!({ "main.ts": "stat();" }))
        .await;

    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(Arc::new(Language::new(
        LanguageConfig {
            name: "TypeScript".into(),
            matcher: (LanguageMatcher {
                path_suffixes: vec!["ts".into()],
                ..LanguageMatcher::default()
            })
            .into(),
            ..LanguageConfig::default()
        },
        None,
    )));
    let mut deno_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            name: "deno-server",
            ..FakeLspAdapter::default()
        },
    );
    let mut other_servers = language_registry.register_fake_lsp(
        "TypeScript",
        FakeLspAdapter {
            name: "other-server",
            ..FakeLspAdapter::default()
        },
    );

    let (_main_buffer, main_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/root/main.ts"), cx)
        })
        .await
        .unwrap();
    let mut deno_server = deno_servers.next().await.unwrap();
    let other_server = other_servers.next().await.unwrap();
    let deno_id = deno_server.server.server_id();
    deno_server.set_request_handler::<deno_ext::VirtualTextDocument, _, _>(|_, _| async move {
        Ok(Some("declare namespace Deno {}\n".to_string()))
    });
    let mut deno_shutdowns =
        deno_server.set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| async { Ok(()) });
    let mut other_shutdowns =
        other_server.set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| async { Ok(()) });
    cx.run_until_parked();

    let lib = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                "deno:/asset/lib.deno.ns.d.ts".parse().unwrap(),
                deno_id,
                cx,
            )
        })
        .await
        .unwrap();
    let _lib_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&lib, cx)
    });
    cx.run_until_parked();

    cx.update(|_| drop(main_handle));
    deno_server
        .receive_notification::<lsp::notification::DidCloseTextDocument>()
        .await;
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |user_settings| {
                user_settings.project.lsp.0.insert(
                    "deno-server".into(),
                    settings::LspSettings {
                        settings: Some(json!({ "lint": true })),
                        ..Default::default()
                    },
                );
            });
        })
    });
    other_shutdowns.next().await.unwrap();
    cx.run_until_parked();
    assert!(deno_shutdowns.next().now_or_never().is_none());
    let lib_servers = project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |lsp_store, cx| {
            lib.update(cx, |lib, cx| {
                lsp_store
                    .running_language_servers_for_local_buffer(lib, cx)
                    .map(|(_, server)| server.server_id())
                    .collect::<Vec<_>>()
            })
        })
    });
    assert_eq!(lib_servers, [deno_id]);
}

struct SharedRustServer {
    project: Entity<Project>,
    fake_server: lsp::FakeLanguageServer,
    main_buffer: Entity<Buffer>,
    _main_handle: OpenLspBufferHandle,
    _external_buffer: Entity<Buffer>,
    visible_worktree_id: WorktreeId,
    invisible_worktree_id: WorktreeId,
}

async fn project_with_shared_rust_server(cx: &mut TestAppContext) -> SharedRustServer {
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/the-root"), json!({ "main.rs": "fn main() {}" }))
        .await;
    fs.insert_tree(
        path!("/the-registry"),
        json!({ "dep": { "src": { "dep.rs": "pub fn dep() {}" } } }),
    )
    .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    let (main_buffer, main_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    let fake_server = fake_servers.next().await.unwrap();
    cx.run_until_parked();
    let visible_worktree_id = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().unwrap().read(cx).id()
    });

    let external_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/the-registry/dep/src/dep.rs")).unwrap(),
                fake_server.server.server_id(),
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();
    let invisible_worktree_id =
        external_buffer.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));
    project.read_with(cx, |project, cx| {
        assert!(
            !project
                .worktree_for_id(invisible_worktree_id, cx)
                .unwrap()
                .read(cx)
                .is_visible()
        );
        assert!(
            project
                .lsp_store()
                .read(cx)
                .has_language_server_seed_for_worktree(invisible_worktree_id)
        );
    });

    SharedRustServer {
        project,
        fake_server,
        main_buffer,
        _main_handle: main_handle,
        _external_buffer: external_buffer,
        visible_worktree_id,
        invisible_worktree_id,
    }
}

#[gpui::test]
async fn test_stopped_shared_server_is_inactive_in_its_own_worktree(cx: &mut TestAppContext) {
    init_test(cx);
    let SharedRustServer {
        project,
        fake_server,
        main_buffer,
        _main_handle,
        _external_buffer,
        visible_worktree_id,
        ..
    } = project_with_shared_rust_server(cx).await;

    project.update(cx, |project, cx| {
        project.stop_language_servers_for_buffers(vec![main_buffer], HashSet::default(), cx)
    });
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        assert_eq!(
            project
                .lsp_store()
                .read(cx)
                .inactive_language_servers()
                .map(|(worktree_id, name, server)| (worktree_id, name.clone(), server.server_id))
                .collect::<Vec<_>>(),
            [(
                visible_worktree_id,
                fake_server.server.name(),
                fake_server.server.server_id()
            )]
        );
    });
}

#[gpui::test]
async fn test_deno_virtual_documents_keep_their_server_across_worktree_removal(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let SharedRustServer {
        project,
        fake_server,
        _main_handle,
        _external_buffer,
        visible_worktree_id,
        invisible_worktree_id,
        ..
    } = project_with_shared_rust_server(cx).await;
    let server_id = fake_server.server.server_id();

    fake_server.set_request_handler::<deno_ext::VirtualTextDocument, _, _>(|_, _| async move {
        Ok(Some("pub fn stub() {}\n".to_string()))
    });
    let stub = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp("deno:/asset/stub.rs".parse().unwrap(), server_id, cx)
        })
        .await
        .unwrap();
    let _stub_handle = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&stub, cx)
    });
    cx.run_until_parked();

    let stub_state = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                stub.update(cx, |stub, cx| {
                    let servers = lsp_store
                        .running_language_servers_for_local_buffer(stub, cx)
                        .map(|(_, server)| server.server_id())
                        .collect::<Vec<_>>();
                    (stub.file().unwrap().worktree_id(cx), servers)
                })
            })
        })
    };
    assert_eq!(stub_state(cx), (visible_worktree_id, vec![server_id]));

    project.update(cx, |project, cx| {
        project.remove_worktree(visible_worktree_id, cx);
    });
    cx.run_until_parked();
    assert_eq!(stub_state(cx), (invisible_worktree_id, vec![server_id]));
}

#[gpui::test]
async fn test_open_buffer_via_lsp_preserves_external_symlink_path(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/shared"),
        json!({ "pkg": { "def.rs": "pub fn def() {}" } }),
    )
    .await;
    fs.insert_tree(
        path!("/project"),
        json!({ "src": { "main.rs": "fn main() {}" } }),
    )
    .await;
    fs.create_symlink(
        path!("/project/pkg").as_ref(),
        PathBuf::from(path!("/shared/pkg")),
    )
    .await
    .unwrap();

    let (project, server_id) =
        project_with_rust_server(fs, path!("/project"), path!("/project/src/main.rs"), cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/project/pkg/def.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        buffer_paths(&buffer, cx),
        (
            "pkg/def.rs".to_string(),
            PathBuf::from(path!("/project/pkg/def.rs"))
        )
    );
    assert_eq!(
        worktree_roots(&project, cx),
        vec![PathBuf::from(path!("/project"))]
    );
}

#[gpui::test]
async fn test_open_buffer_via_lsp_maps_external_symlink_target(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/shared"),
        json!({ "pkg": { "def.rs": "pub fn def() {}", "other.rs": "pub fn other() {}" } }),
    )
    .await;
    fs.insert_tree(
        path!("/project"),
        json!({ "src": { "main.rs": "fn main() {}" } }),
    )
    .await;
    fs.create_symlink(
        path!("/project/pkg").as_ref(),
        PathBuf::from(path!("/shared/pkg")),
    )
    .await
    .unwrap();

    let (project, server_id) =
        project_with_rust_server(fs, path!("/project"), path!("/project/src/main.rs"), cx).await;

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/project/pkg/def.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/shared/pkg/other.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        buffer_paths(&buffer, cx),
        (
            "pkg/other.rs".to_string(),
            PathBuf::from(path!("/project/pkg/other.rs"))
        )
    );
    assert_eq!(
        worktree_roots(&project, cx),
        vec![PathBuf::from(path!("/project"))]
    );
}

#[gpui::test]
async fn test_open_buffer_via_lsp_maps_external_symlink_target_with_scan_symlinks_always(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.executor().allow_parking();
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.scan_symlinks = Some(ScanSymlinksSetting::Always);
            });
        });
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/shared"),
        json!({ "pkg": { "other.rs": "pub fn other() {}" } }),
    )
    .await;
    fs.insert_tree(
        path!("/project"),
        json!({ "src": { "main.rs": "fn main() {}" } }),
    )
    .await;
    fs.create_symlink(
        path!("/project/pkg").as_ref(),
        PathBuf::from(path!("/shared/pkg")),
    )
    .await
    .unwrap();

    let (project, server_id) =
        project_with_rust_server(fs, path!("/project"), path!("/project/src/main.rs"), cx).await;

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/shared/pkg/other.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        buffer_paths(&buffer, cx),
        (
            "pkg/other.rs".to_string(),
            PathBuf::from(path!("/project/pkg/other.rs"))
        )
    );
    assert_eq!(
        worktree_roots(&project, cx),
        vec![PathBuf::from(path!("/project"))]
    );
}

#[gpui::test]
async fn test_open_buffer_via_lsp_case_variant_in_unscanned_dir(cx: &mut TestAppContext) {
    init_test(cx);
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.set_case_sensitive(false);
    fs.insert_tree(
        path!("/root"),
        json!({
            ".gitignore": "ignored\n",
            "src": { "main.rs": "fn main() {}" },
            "ignored": { "lib.rs": "pub fn lib() {}" },
        }),
    )
    .await;

    let (project, server_id) =
        project_with_rust_server(fs, path!("/root"), path!("/root/src/main.rs"), cx).await;
    assert_eq!(
        worktree_entries(&project, cx),
        vec!["", ".gitignore", "ignored", "src", "src/main.rs"]
    );

    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer_via_lsp(
                Uri::from_file_path(path!("/root/IGNORED/LIB.rs")).unwrap(),
                server_id,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();

    assert_eq!(
        buffer_paths(&buffer, cx),
        (
            "ignored/lib.rs".to_string(),
            PathBuf::from(path!("/root/ignored/lib.rs"))
        )
    );
    assert_eq!(
        worktree_roots(&project, cx),
        vec![PathBuf::from(path!("/root"))]
    );
    assert_eq!(
        worktree_entries(&project, cx),
        vec![
            "",
            ".gitignore",
            "ignored",
            "ignored/lib.rs",
            "src",
            "src/main.rs"
        ]
    );
}

#[test]
fn test_rpc_log_grouping_separates_timed_messages() {
    for (received, direction) in [(false, "Send"), (true, "Receive")] {
        let mut header_state = TestRpcLogHeaderState::new();

        assert_eq!(
            header_state.header_for_message(received, None),
            Some(format!("\n// {direction}:"))
        );
        assert_eq!(header_state.header_for_message(received, None), None);
        assert_eq!(
            header_state.header_for_message(received, Some(Duration::from_millis(53))),
            Some(format!("\n// {direction} (took 53.0ms):"))
        );
        assert_eq!(
            header_state.header_for_message(received, None),
            Some(format!("\n// {direction}:"))
        );
        assert_eq!(header_state.header_for_message(received, None), None);
    }
}

#[test]
fn test_rpc_request_tracker_distinguishes_request_directions() {
    let mut tracker = TestRpcRequestTracker::new();
    let started_at = Instant::now();

    assert_eq!(
        tracker.observe(
            false,
            r#"{"jsonrpc":"2.0","id":1,"method":"textDocument/hover"}"#,
            started_at,
        ),
        None
    );
    assert_eq!(
        tracker.observe(
            true,
            r#"{"jsonrpc":"2.0","id":1,"method":"workspace/configuration"}"#,
            started_at + Duration::from_millis(10),
        ),
        None
    );
    assert_eq!(
        tracker.observe(
            false,
            r#"{"jsonrpc":"2.0","id":1,"result":[]}"#,
            started_at + Duration::from_millis(30),
        ),
        Some(Duration::from_millis(20))
    );
    assert_eq!(
        tracker.observe(
            true,
            r#"{"jsonrpc":"2.0","id":1,"result":null}"#,
            started_at + Duration::from_millis(50),
        ),
        Some(Duration::from_millis(50))
    );
}

#[test]
fn test_rpc_request_tracker_decodes_ids_and_times_cancelled_requests() {
    let mut tracker = TestRpcRequestTracker::new();
    let started_at = Instant::now();

    tracker.observe(
        true,
        r#"{"jsonrpc":"2.0","id":"foo\u002fbar","method":"workspace/configuration"}"#,
        started_at,
    );
    assert_eq!(
        tracker.observe(
            false,
            r#"{"jsonrpc":"2.0","id":"foo/bar","result":[]}"#,
            started_at + Duration::from_millis(25),
        ),
        Some(Duration::from_millis(25))
    );

    tracker.observe(
        false,
        r#"{"jsonrpc":"2.0","id":7,"method":"textDocument/hover"}"#,
        started_at,
    );
    tracker.observe(
        false,
        r#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":7}}"#,
        started_at + Duration::from_millis(1),
    );
    assert_eq!(tracker.pending_request_count(), 1);
    assert_eq!(
        tracker.observe(
            true,
            r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32800,"message":"Request was cancelled"}}"#,
            started_at + Duration::from_millis(10),
        ),
        Some(Duration::from_millis(10))
    );
    assert_eq!(tracker.pending_request_count(), 0);
}

#[test]
fn test_rpc_request_tracker_bounds_unanswered_requests() {
    let mut tracker = TestRpcRequestTracker::new();
    let started_at = Instant::now();
    let max_pending_requests = TestRpcRequestTracker::max_pending_requests();

    for id in 0..=max_pending_requests {
        tracker.observe(
            false,
            &format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"textDocument/hover"}}"#),
            started_at + Duration::from_nanos(id as u64),
        );
    }

    assert_eq!(tracker.pending_request_count(), max_pending_requests);
    assert_eq!(
        tracker.observe(
            true,
            r#"{"jsonrpc":"2.0","id":0,"result":null}"#,
            started_at + Duration::from_secs(1),
        ),
        None
    );
    assert!(
        tracker
            .observe(
                true,
                r#"{"jsonrpc":"2.0","id":1,"result":null}"#,
                started_at + Duration::from_secs(1),
            )
            .is_some()
    );
}

#[test]
fn test_rpc_log_duration_proto_roundtrip() {
    let log_type = LanguageServerLogType::Rpc {
        received: true,
        elapsed: Some(Duration::from_micros(1234)),
    };

    assert_eq!(
        LanguageServerLogType::from_proto(log_type.to_proto()),
        log_type
    );
}

#[test]
fn test_glob_literal_prefix() {
    assert_eq!(glob_literal_prefix(Path::new("**/*.js")), Path::new(""));
    assert_eq!(
        glob_literal_prefix(Path::new("node_modules/**/*.js")),
        Path::new("node_modules")
    );
    assert_eq!(
        glob_literal_prefix(Path::new("foo/{bar,baz}.js")),
        Path::new("foo")
    );
    assert_eq!(
        glob_literal_prefix(Path::new("foo/bar/baz.js")),
        Path::new("foo/bar/baz.js")
    );

    #[cfg(target_os = "windows")]
    {
        assert_eq!(glob_literal_prefix(Path::new("**\\*.js")), Path::new(""));
        assert_eq!(
            glob_literal_prefix(Path::new("node_modules\\**/*.js")),
            Path::new("node_modules")
        );
        assert_eq!(
            glob_literal_prefix(Path::new("foo/{bar,baz}.js")),
            Path::new("foo")
        );
        assert_eq!(
            glob_literal_prefix(Path::new("foo\\bar\\baz.js")),
            Path::new("foo/bar/baz.js")
        );
    }
}

#[test]
fn test_multi_len_chars_normalization() {
    let mut label = CodeLabel::new(
        "myElˇ (parameter) myElˇ: {\n    foo: string;\n}".to_string(),
        0..6,
        vec![(0..6, HighlightId::new(1))],
    );
    ensure_uniform_list_compatible_label(&mut label);
    assert_eq!(
        label,
        CodeLabel::new(
            "myElˇ (parameter) myElˇ: { foo: string; }".to_string(),
            0..6,
            vec![(0..6, HighlightId::new(1))],
        )
    );
}

#[test]
fn test_completion_label_snippet_normalization() {
    for line_ending in ["\n", "\r\n", "\r"] {
        let text = "
            #[cfg(test)]
            mod tests {
                use super::*;

                #[test]
                fn test_name() {

                }
            }"
        .unindent()
        .replace('\n', line_ending);
        let name_start = text.find("test_name").expect("snippet has a test name");
        let text_len = text.len();
        let mut label = CodeLabel::new(
            text,
            0..text_len,
            vec![
                (0..12, HighlightId::new(1)),
                (name_start..name_start + 9, HighlightId::TABSTOP_REPLACE_ID),
            ],
        );

        ensure_uniform_list_compatible_label(&mut label);

        assert_eq!(
            label,
            CodeLabel::new(
                "#[cfg(test)] mod tests { use super::*; #[test] fn test_name() { } }".to_string(),
                0..67,
                vec![
                    (0..12, HighlightId::new(1)),
                    (50..59, HighlightId::TABSTOP_REPLACE_ID),
                ],
            ),
            "line ending: {line_ending:?}",
        );
    }
}

#[test]
fn test_completion_label_unicode_normalization() {
    for line_ending in ["\n", "\r\n", "\r"] {
        let text = "
            héllo {
                🦀value: 世界,
            }"
        .unindent()
        .replace('\n', line_ending);
        let value_start = text.find("🦀value").expect("label has a value");
        let type_start = text.find("世界").expect("label has a type");
        let text_len = text.len();
        let mut label = CodeLabel::new(
            text,
            value_start..value_start + 9,
            vec![
                (0..text_len, HighlightId::new(0)),
                (0..6, HighlightId::new(1)),
                (
                    value_start..value_start + 9,
                    HighlightId::TABSTOP_REPLACE_ID,
                ),
                (type_start..type_start + 6, HighlightId::new(2)),
            ],
        );

        ensure_uniform_list_compatible_label(&mut label);

        assert_eq!(
            label,
            CodeLabel::new(
                "héllo { 🦀value: 世界, }".to_string(),
                9..18,
                vec![
                    (0..29, HighlightId::new(0)),
                    (0..6, HighlightId::new(1)),
                    (9..18, HighlightId::TABSTOP_REPLACE_ID),
                    (20..26, HighlightId::new(2)),
                ],
            ),
            "line ending: {line_ending:?}",
        );
    }
}

#[test]
fn test_completion_label_whitespace_normalization() {
    for line_ending in ["\n", "\r\n", "\r", "\n\r", "\r\r\n"] {
        for before in ["", " ", " \t "] {
            for after in ["", " ", " \t "] {
                let mut label = CodeLabel::plain(format!("{before}{line_ending}{after}"), None);
                ensure_uniform_list_compatible_label(&mut label);
                assert_eq!(label, CodeLabel::plain(" ".to_string(), None));
            }
        }
    }

    for text in ["", " ", " \t ", "héllo  世界", "héllo\t世界"] {
        let mut label = CodeLabel::plain(text.to_string(), None);
        let expected = label.clone();
        ensure_uniform_list_compatible_label(&mut label);
        assert_eq!(label, expected);
    }
}

#[test]
fn test_trailing_newline_in_completion_documentation() {
    let doc =
        lsp::Documentation::String("Inappropriate argument value (of correct type).\n".to_string());
    let completion_doc: CompletionDocumentation = doc.into();
    assert!(
        matches!(completion_doc, CompletionDocumentation::SingleLine(s) if s == "Inappropriate argument value (of correct type).")
    );

    let doc = lsp::Documentation::String("  some value  \n".to_string());
    let completion_doc: CompletionDocumentation = doc.into();
    assert!(matches!(
        completion_doc,
        CompletionDocumentation::SingleLine(s) if s == "some value"
    ));
}

#[gpui::test]
async fn test_user_initialization_options_override_adapter_arrays(cx: &mut TestAppContext) {
    init_test(cx);

    let user_settings = serde_json::json!({
        "lsp": {
            "the-fake-language-server": {
                "initialization_options": {
                    "preview": {
                        "background": {
                            "enabled": true,
                            "args": ["--data-plane-host=127.0.0.1:23635", "--invert-colors=never"],
                        },
                    },
                    "plugins": ["user-plugin"],
                    "userOnly": ["user"],
                },
            },
        },
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            ".zed": {
                "settings.json": user_settings.to_string(),
            },
            "main.rs": "fn main() {}",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let sent_initialization_options = Arc::new(Mutex::new(None));
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-fake-language-server",
            initialization_options: Some(json!({
                "preview": {
                    "background": {
                        "args": ["--data-plane-host=127.0.0.1:23635", "--invert-colors=never"],
                        "partialRendering": true,
                    },
                },
                "plugins": ["default-plugin", "user-plugin"],
                "adapterOnly": [1, 2],
            })),
            initializer: Some(Box::new({
                let sent_initialization_options = sent_initialization_options.clone();
                move |fake_server| {
                    let sent_initialization_options = sent_initialization_options.clone();
                    fake_server.set_request_handler::<lsp::request::Initialize, _, _>(
                        move |params, _| {
                            *sent_initialization_options.lock() = params.initialization_options;
                            async move { Ok(lsp::InitializeResult::default()) }
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );
    cx.run_until_parked();

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    assert_eq!(
        sent_initialization_options.lock().take(),
        Some(json!({
            "preview": {
                "background": {
                    "enabled": true,
                    "args": ["--data-plane-host=127.0.0.1:23635", "--invert-colors=never"],
                    "partialRendering": true,
                },
            },
            "plugins": ["user-plugin"],
            "adapterOnly": [1, 2],
            "userOnly": ["user"],
        })),
    );
}

#[gpui::test]
async fn test_other_adapters_lsp_configuration_contributions_are_unioned(cx: &mut TestAppContext) {
    init_test(cx);

    let user_settings = serde_json::json!({
        "lsp": {
            "the-fake-language-server": {
                "initialization_options": {
                    "languages": ["user-lang"],
                    "userOnly": true,
                },
            },
        },
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/the-root"),
        json!({
            ".zed": {
                "settings.json": user_settings.to_string(),
            },
            "main.rs": "fn main() {}",
        }),
    )
    .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let main_server_name = LanguageServerName("the-fake-language-server".into());
    for (language, server_name, plugin, lang, memory) in [
        ("Vue", "vue-language-server", "vue-plugin", "vue", 4096),
        (
            "Astro",
            "astro-language-server",
            "astro-plugin",
            "astro",
            2048,
        ),
    ] {
        let contribution = json!({
            "tsserver": {
                "globalPlugins": ["shared-plugin", plugin],
                "maxMemory": memory,
            },
            "languages": [lang],
        });
        language_registry.register_fake_lsp_adapter(
            language,
            FakeLspAdapter {
                name: server_name,
                additional_initialization_options: HashMap::from_iter([(
                    main_server_name.clone(),
                    contribution.clone(),
                )]),
                additional_workspace_configuration: HashMap::from_iter([(
                    main_server_name.clone(),
                    contribution,
                )]),
                ..FakeLspAdapter::default()
            },
        );
    }

    let sent_initialization_options = Arc::new(Mutex::new(None));
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-fake-language-server",
            initialization_options: Some(json!({
                "tsserver": {
                    "globalPlugins": ["default-plugin"],
                },
                "languages": ["default-lang"],
            })),
            initializer: Some(Box::new({
                let sent_initialization_options = sent_initialization_options.clone();
                move |fake_server| {
                    let sent_initialization_options = sent_initialization_options.clone();
                    fake_server.set_request_handler::<lsp::request::Initialize, _, _>(
                        move |params, _| {
                            *sent_initialization_options.lock() = params.initialization_options;
                            async move { Ok(lsp::InitializeResult::default()) }
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );
    cx.run_until_parked();

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut fake_server = fake_servers.next().await.unwrap();
    let workspace_configuration = fake_server
        .receive_notification::<lsp::notification::DidChangeConfiguration>()
        .await
        .settings;
    cx.run_until_parked();

    assert_eq!(
        sent_initialization_options.lock().take(),
        Some(json!({
            "tsserver": {
                "globalPlugins": ["default-plugin", "shared-plugin", "astro-plugin", "vue-plugin"],
                "maxMemory": 4096,
            },
            "languages": ["user-lang"],
            "userOnly": true,
        })),
    );
    assert_eq!(
        workspace_configuration,
        json!({
            "tsserver": {
                "globalPlugins": ["shared-plugin", "astro-plugin", "vue-plugin"],
                "maxMemory": 4096,
            },
            "languages": ["astro", "vue"],
        }),
    );
}

#[gpui::test]
async fn test_initialization_options_contributions_without_own_options(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/the-root"), json!({ "main.rs": "fn main() {}" }))
        .await;

    let project = Project::test(fs, [path!("/the-root").as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());

    let contribution = json!({
        "tsserver": {
            "globalPlugins": ["vue-plugin"],
        },
    });
    language_registry.register_fake_lsp_adapter(
        "Vue",
        FakeLspAdapter {
            name: "vue-language-server",
            additional_initialization_options: HashMap::from_iter([(
                LanguageServerName("the-fake-language-server".into()),
                contribution.clone(),
            )]),
            ..FakeLspAdapter::default()
        },
    );

    let sent_initialization_options = Arc::new(Mutex::new(None));
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "the-fake-language-server",
            initialization_options: None,
            initializer: Some(Box::new({
                let sent_initialization_options = sent_initialization_options.clone();
                move |fake_server| {
                    let sent_initialization_options = sent_initialization_options.clone();
                    fake_server.set_request_handler::<lsp::request::Initialize, _, _>(
                        move |params, _| {
                            *sent_initialization_options.lock() =
                                Some(params.initialization_options);
                            async move { Ok(lsp::InitializeResult::default()) }
                        },
                    );
                }
            })),
            ..FakeLspAdapter::default()
        },
    );
    cx.run_until_parked();

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/the-root/main.rs"), cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    assert_eq!(
        sent_initialization_options.lock().take(),
        Some(Some(contribution)),
    );
}

async fn project_with_rust_server(
    fs: Arc<FakeFs>,
    root: &str,
    first_file: &str,
    cx: &mut TestAppContext,
) -> (Entity<Project>, LanguageServerId) {
    let project = Project::test(fs, [root.as_ref()], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp("Rust", FakeLspAdapter::default());

    project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(first_file, cx)
        })
        .await
        .unwrap();
    fake_servers.next().await.unwrap();
    cx.run_until_parked();

    let server_id = project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .language_server_statuses()
            .next()
            .unwrap()
            .0
    });
    (project, server_id)
}

fn buffer_paths(buffer: &Entity<Buffer>, cx: &TestAppContext) -> (String, PathBuf) {
    buffer.read_with(cx, |buffer, cx| {
        let file = File::from_dyn(buffer.file()).unwrap();
        (file.path.as_unix_str().to_string(), file.abs_path(cx))
    })
}

fn worktree_roots(project: &Entity<Project>, cx: &TestAppContext) -> Vec<PathBuf> {
    project.read_with(cx, |project, cx| {
        project
            .worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    })
}

fn worktree_entries(project: &Entity<Project>, cx: &TestAppContext) -> Vec<String> {
    project.read_with(cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap();
        worktree
            .read(cx)
            .snapshot()
            .entries(true, 0)
            .map(|entry| entry.path.as_unix_str().to_string())
            .collect()
    })
}

#[gpui::test(iterations = 10)]
async fn test_runtime_lease_preserves_buffers_and_manual_stop(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp("Rust", FakeLspAdapter::default());
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let background = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut shutdowns = server
        .set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| futures::future::ready(Ok(())));
    drop(foreground);
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!(shutdowns.next().now_or_never().is_none());
    drop(background);
    shutdowns.next().await.unwrap();
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// retained edit\n")], None, cx)
    });
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let mut resumed = servers.next().await.unwrap();
    let opened = resumed
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let expected_text = buffer.read_with(cx, |buffer, _| {
        buffer
            .line_ending()
            .apply("// retained edit\nfn main() {}".into())
    });
    assert_eq!(opened.text_document.text, expected_text);
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    let store = project.read_with(cx, |project, _| project.lsp_store());
    store.update(cx, |store, cx| store.stop_all_language_servers(cx));
    cx.run_until_parked();
    drop(foreground);
    cx.run_until_parked();
    let _foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!(servers.next().now_or_never().is_none());
}

#[gpui::test(iterations = 10)]
async fn test_document_highlights_do_not_resume_a_suspended_project(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                document_highlight_provider: Some(lsp::OneOf::Left(true)),
                hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    servers.next().await.unwrap();
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));

    let highlights = project
        .update(cx, |project, cx| {
            project.document_highlights(&buffer, 3, cx)
        })
        .await
        .unwrap();
    assert!(highlights.is_empty());
    cx.run_until_parked();
    assert!(servers.next().now_or_never().is_none());
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));

    let _hover = project.update(cx, |project, cx| project.hover(&buffer, 3, cx));
    servers.next().await.unwrap();
}

fn inactive_language_servers(
    store: &Entity<LspStore>,
    cx: &TestAppContext,
) -> Vec<(LanguageServerName, InactiveLanguageServerState)> {
    store.read_with(cx, |store, _| {
        let mut inactive = store
            .inactive_language_servers()
            .map(|(_, name, server)| (name.clone(), server.state.clone()))
            .collect::<Vec<_>>();
        inactive.sort_by(|(left, _), (right, _)| left.0.cmp(&right.0));
        inactive
    })
}

#[gpui::test]
async fn test_failed_language_server_is_recorded_until_it_starts(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let starts = Arc::new(AtomicUsize::new(0));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "flaky-server",
            initializer: Some(Box::new({
                let starts = starts.clone();
                move |server| {
                    if starts.fetch_add(1, Ordering::SeqCst) == 0 {
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            |_, _| async move { anyhow::bail!("server unavailable") },
                        );
                    }
                }
            })),
            ..Default::default()
        },
    );
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    servers.next().await.unwrap();
    cx.run_until_parked();

    let store = project.read_with(cx, |project, _| project.lsp_store());
    let inactive = inactive_language_servers(&store, cx);
    assert_eq!(inactive.len(), 1);
    assert_eq!(
        inactive[0].0,
        LanguageServerName::new_static("flaky-server")
    );
    assert!(
        matches!(
            &inactive[0].1,
            InactiveLanguageServerState::Failed { error } if !error.is_empty()
        ),
        "the failed start should be recorded with its error, got {:?}",
        inactive[0].1
    );

    store.update(cx, |store, cx| {
        store.restart_language_servers_for_buffers(
            vec![buffer.clone()],
            HashSet::default(),
            true,
            cx,
        )
    });
    servers.next().await.unwrap();
    cx.run_until_parked();
    assert_eq!(inactive_language_servers(&store, cx), Vec::new());
}

#[gpui::test]
async fn test_starting_one_server_after_stop_all_leaves_the_others_stopped(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/runtime"),
        json!({ "main.rs": "fn main() {}", "config.json": "{}" }),
    )
    .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    languages.add(json_lang());
    let mut json_servers = languages.register_fake_lsp(
        "JSON",
        FakeLspAdapter {
            name: "json-server",
            ..Default::default()
        },
    );
    let mut first_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "first-server",
            ..Default::default()
        },
    );
    let mut second_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "second-server",
            ..Default::default()
        },
    );
    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    first_servers.next().await.unwrap();
    second_servers.next().await.unwrap();
    cx.run_until_parked();

    let store = project.read_with(cx, |project, _| project.lsp_store());
    store.update(cx, |store, cx| store.stop_all_language_servers(cx));
    cx.run_until_parked();
    assert_eq!(
        inactive_language_servers(&store, cx),
        [
            (
                LanguageServerName::new_static("first-server"),
                InactiveLanguageServerState::Stopped
            ),
            (
                LanguageServerName::new_static("second-server"),
                InactiveLanguageServerState::Stopped
            ),
        ]
    );

    store.update(cx, |store, cx| {
        store.restart_language_servers_for_buffers(
            Vec::new(),
            HashSet::from_iter([LanguageServerSelector::Name(
                LanguageServerName::new_static("second-server"),
            )]),
            true,
            cx,
        )
    });
    second_servers.next().await.unwrap();
    cx.run_until_parked();
    assert!(first_servers.next().now_or_never().is_none());
    assert_eq!(
        inactive_language_servers(&store, cx),
        [(
            LanguageServerName::new_static("first-server"),
            InactiveLanguageServerState::Stopped
        )]
    );

    let (_json_buffer, _json_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/config.json"), cx)
        })
        .await
        .unwrap();
    json_servers.next().await.unwrap();
    cx.run_until_parked();
    assert!(first_servers.next().now_or_never().is_none());
}

#[gpui::test]
async fn test_stopped_server_can_start_only_with_an_open_file_it_handles(cx: &mut TestAppContext) {
    use std::{cell::Cell, rc::Rc};

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/runtime"),
        json!({ "main.rs": "fn main() {}", "config.json": "{}" }),
    )
    .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    languages.add(json_lang());
    let _json_servers = languages.register_fake_lsp(
        "JSON",
        FakeLspAdapter {
            name: "json-server",
            ..Default::default()
        },
    );
    let mut rust_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "rust-server",
            ..Default::default()
        },
    );
    let (rust_buffer, rust_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    rust_servers.next().await.unwrap();
    cx.run_until_parked();

    let store = project.read_with(cx, |project, _| project.lsp_store());
    let changes = Rc::new(Cell::new(0));
    let _subscription = cx.update(|cx| {
        let changes = changes.clone();
        cx.subscribe(&store, move |_, event, _| {
            if matches!(event, LspStoreEvent::InactiveLanguageServersChanged) {
                changes.set(changes.get() + 1);
            }
        })
    });
    store.update(cx, |store, cx| store.stop_all_language_servers(cx));
    cx.run_until_parked();
    assert_eq!(changes.get(), 1);

    let worktree_id =
        rust_buffer.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));
    let rust_server = LanguageServerName::new_static("rust-server");
    let json_server = LanguageServerName::new_static("json-server");
    let can_start = |worktree_id, name: &LanguageServerName, cx: &TestAppContext| {
        store.read_with(cx, |store, cx| {
            store.has_open_buffer_for_language_server(worktree_id, name, cx)
        })
    };
    assert!(can_start(Some(worktree_id), &rust_server, cx));
    assert!(can_start(None, &rust_server, cx));
    assert!(!can_start(
        Some(WorktreeId::from_proto(999)),
        &rust_server,
        cx
    ));
    assert!(!can_start(Some(worktree_id), &json_server, cx));

    let _json_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/runtime/config.json"), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    assert!(!can_start(Some(worktree_id), &json_server, cx));

    cx.update(|_| drop(rust_handle));
    cx.run_until_parked();
    assert!(!can_start(Some(worktree_id), &rust_server, cx));
}

#[gpui::test(iterations = 10)]
async fn test_runtime_resume_only_registers_buffers_with_live_lsp_handles(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/runtime"),
        json!({ "main.rs": "fn main() {}", "background.rs": "fn background() {}" }),
    )
    .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp("Rust", FakeLspAdapter::default());
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let background = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/runtime/background.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let mut resumed = servers.next().await.unwrap();
    let opened = resumed
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    assert_eq!(
        opened.text_document.uri,
        Uri::from_file_path(path!("/runtime/main.rs")).unwrap()
    );
    cx.run_until_parked();
    assert!(
        resumed
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .now_or_never()
            .is_none()
    );
    cx.update(|_| drop(handle));
    resumed
        .receive_notification::<lsp::notification::DidCloseTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    let _foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!(servers.next().now_or_never().is_none());
    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.text()),
        "fn main() {}"
    );
    assert_eq!(
        background.read_with(cx, |buffer, _| buffer.text()),
        "fn background() {}"
    );
}

#[gpui::test(iterations = 10)]
async fn test_runtime_resume_tolerates_failed_optional_server(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let requests = Arc::new(AtomicUsize::new(0));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let requests = requests.clone();
                move |server| {
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::Rename, _, _>(move |_, _| {
                        requests.fetch_add(1, Ordering::SeqCst);
                        async move { Ok(None) }
                    });
                }
            })),
            ..Default::default()
        },
    );
    let starts = Arc::new(AtomicUsize::new(0));
    let mut optional_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "optional-server",
            initializer: Some(Box::new({
                let starts = starts.clone();
                move |server| {
                    if starts.fetch_add(1, Ordering::SeqCst) == 1 {
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            |_, _| async move { anyhow::bail!("optional server unavailable") },
                        );
                    }
                }
            })),
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut optional = optional_servers.next().await.unwrap();
    optional
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));

    let _foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let mut resumed = servers.next().await.unwrap();
    resumed
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let _failed = optional_servers.next().await.unwrap();
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    project
        .update(cx, |project, cx| {
            project.perform_rename(buffer.clone(), 3, "renamed".into(), None, cx)
        })
        .await
        .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let store = project.read_with(cx, |project, _| project.lsp_store());
    store
        .update(cx, |store, cx| store.resume_language_servers(cx))
        .await
        .unwrap();
    let mut retried = optional_servers.next().await.unwrap();
    retried
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    assert_eq!(starts.load(Ordering::SeqCst), 3);
    assert!(servers.next().now_or_never().is_none());
}

#[gpui::test(iterations = 10)]
async fn test_runtime_resume_does_not_wait_for_optional_server(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let requests = Arc::new(AtomicUsize::new(0));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Left(true)),
                completion_provider: Some(Default::default()),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let requests = requests.clone();
                move |server| {
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::Completion, _, _>(|_, _| async {
                        Ok(Some(lsp::CompletionResponse::Array(vec![
                            lsp::CompletionItem {
                                label: "ready".into(),
                                ..Default::default()
                            },
                        ])))
                    });
                    server.set_request_handler::<lsp::request::Rename, _, _>(move |_, _| {
                        requests.fetch_add(1, Ordering::SeqCst);
                        async move { Ok(None) }
                    });
                }
            })),
            ..Default::default()
        },
    );
    let starts = Arc::new(AtomicUsize::new(0));
    let optional_requests = Arc::new(AtomicUsize::new(0));
    let (release, wait) = futures::channel::oneshot::channel();
    let wait = Arc::new(Mutex::new(Some(wait)));
    let (answer, wait_for_answer) = futures::channel::oneshot::channel();
    let wait_for_answer = wait_for_answer.shared();
    let mut optional_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "optional-server",
            initializer: Some(Box::new({
                let starts = starts.clone();
                let optional_requests = optional_requests.clone();
                move |server| {
                    let optional_requests = optional_requests.clone();
                    server.set_request_handler::<lsp::request::Rename, _, _>(move |_, _| {
                        optional_requests.fetch_add(1, Ordering::SeqCst);
                        async move { Ok(None) }
                    });
                    if starts.fetch_add(1, Ordering::SeqCst) == 1 {
                        let wait_for_answer = wait_for_answer.clone();
                        server.set_request_handler::<lsp::request::Completion, _, _>(
                            move |_, _| {
                                let wait = wait_for_answer.clone();
                                async move {
                                    wait.await.unwrap();
                                    Ok(Some(lsp::CompletionResponse::Array(vec![
                                        lsp::CompletionItem {
                                            label: "late".into(),
                                            ..Default::default()
                                        },
                                    ])))
                                }
                            },
                        );
                        let wait = wait.clone();
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            move |_, _| {
                                let wait = wait.lock().take().unwrap();
                                async move {
                                    wait.await.unwrap();
                                    Ok(lsp::InitializeResult {
                                        capabilities: lsp::ServerCapabilities {
                                            rename_provider: Some(lsp::OneOf::Left(true)),
                                            completion_provider: Some(Default::default()),
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                }
                            },
                        );
                    }
                }
            })),
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut optional = optional_servers.next().await.unwrap();
    optional
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));

    let _foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let mut resumed = servers.next().await.unwrap();
    resumed
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut pending = optional_servers.next().await.unwrap();
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    project
        .update(cx, |project, cx| {
            project.perform_rename(buffer.clone(), 3, "renamed".into(), None, cx)
        })
        .await
        .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let mut targeted_rename = project.update(cx, |project, cx| {
        project.perform_rename(
            buffer.clone(),
            3,
            "targeted".into(),
            Some(pending.server.server_id()),
            cx,
        )
    });
    cx.run_until_parked();
    assert!((&mut targeted_rename).now_or_never().is_none());
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(optional_requests.load(Ordering::SeqCst), 0);
    let store = project.read_with(cx, |project, _| project.lsp_store());
    store.read_with(cx, |store, _| {
        assert_eq!(
            store
                .starting_language_servers()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["optional-server"]
        );
    });
    let request = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.completion_responses(
                &buffer,
                buffer.read(cx).anchor_after(3),
                project::DEFAULT_COMPLETION_CONTEXT,
                cx,
            )
        })
    };
    let mut first = request(cx);
    assert_eq!(
        first.next().await.unwrap().unwrap().completions[0].new_text,
        "ready"
    );
    assert!(first.next().now_or_never().is_none());
    release.send(()).unwrap();
    pending
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    targeted_rename.await.unwrap();
    cx.run_until_parked();
    store.read_with(cx, |store, _| {
        assert!(store.starting_language_servers().next().is_none())
    });
    assert!(first.next().now_or_never().is_none());
    // Both servers are now running, but one is still slow to answer.
    let mut second = request(cx);
    assert_eq!(
        second.next().await.unwrap().unwrap().completions[0].new_text,
        "ready"
    );
    assert!(second.next().now_or_never().is_none());
    answer.send(()).unwrap();
    for mut responses in [first, second] {
        assert_eq!(
            responses.next().await.unwrap().unwrap().completions[0].new_text,
            "late"
        );
        assert!(responses.next().await.is_none());
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(optional_requests.load(Ordering::SeqCst), 1);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert!(servers.next().now_or_never().is_none());
}

#[gpui::test(iterations = 10)]
async fn test_runtime_formatting_waits_only_for_selected_servers(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let requests = Arc::new(AtomicUsize::new(0));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                document_formatting_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let requests = requests.clone();
                move |server| {
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::Formatting, _, _>(move |_, _| {
                        requests.fetch_add(1, Ordering::SeqCst);
                        async move { Ok(None) }
                    });
                }
            })),
            ..Default::default()
        },
    );
    let starts = Arc::new(AtomicUsize::new(0));
    let (release, wait) = futures::channel::oneshot::channel();
    let wait = Arc::new(Mutex::new(Some(wait)));
    let mut optional_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "optional-server",
            capabilities: lsp::ServerCapabilities {
                document_formatting_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let starts = starts.clone();
                let requests = requests.clone();
                move |server| {
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::Formatting, _, _>(move |_, _| {
                        requests.fetch_add(1, Ordering::SeqCst);
                        async move { Ok(None) }
                    });
                    if starts.fetch_add(1, Ordering::SeqCst) == 1 {
                        let wait = wait.clone();
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            move |_, _| {
                                let wait = wait.lock().take().unwrap();
                                async move {
                                    wait.await.unwrap();
                                    Ok(lsp::InitializeResult {
                                        capabilities: lsp::ServerCapabilities {
                                            document_formatting_provider: Some(lsp::OneOf::Left(
                                                true,
                                            )),
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                }
                            },
                        );
                    }
                }
            })),
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut optional = optional_servers.next().await.unwrap();
    optional
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));

    let _foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let mut resumed = servers.next().await.unwrap();
    resumed
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut pending = optional_servers.next().await.unwrap();
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    use language::language_settings::{Formatter, FormatterList};
    use settings::{LanguageServerFormatterSpecifier, SettingsStore};
    for formatter in [
        Formatter::None,
        Formatter::LanguageServer(LanguageServerFormatterSpecifier::Specific {
            name: "the-fake-language-server".into(),
        }),
        Formatter::LanguageServer(LanguageServerFormatterSpecifier::Current),
    ] {
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.formatter =
                        Some(FormatterList::Single(formatter));
                });
            })
        });
        project
            .update(cx, |project, cx| {
                project.format(
                    collections::HashSet::from_iter([buffer.clone()]),
                    LspFormatTarget::Buffers,
                    false,
                    FormatTrigger::Manual,
                    cx,
                )
            })
            .await
            .unwrap();
    }
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter =
                    Some(FormatterList::Single(Formatter::External {
                        command: "nonexistent-runtime-test-formatter".into(),
                        arguments: None,
                    }));
            });
        })
    });
    let external_error = project
        .update(cx, |project, cx| {
            project.format(
                collections::HashSet::from_iter([buffer.clone()]),
                LspFormatTarget::Buffers,
                false,
                FormatTrigger::Manual,
                cx,
            )
        })
        .await
        .unwrap_err();
    assert!(external_error.to_string().contains("external command"));

    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.formatter = Some(FormatterList::Single(
                    Formatter::LanguageServer(LanguageServerFormatterSpecifier::Specific {
                        name: "optional-server".into(),
                    }),
                ));
            });
        })
    });
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.format_on_save =
                    Some(language::language_settings::FormatOnSave::Off);
            });
        })
    });
    project
        .update(cx, |project, cx| {
            project.format(
                collections::HashSet::from_iter([buffer.clone()]),
                LspFormatTarget::Buffers,
                false,
                FormatTrigger::Save,
                cx,
            )
        })
        .await
        .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    let mut format = project.update(cx, |project, cx| {
        project.format(
            collections::HashSet::from_iter([buffer.clone()]),
            LspFormatTarget::Buffers,
            false,
            FormatTrigger::Manual,
            cx,
        )
    });
    cx.run_until_parked();
    assert!((&mut format).now_or_never().is_none());
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    release.send(()).unwrap();
    pending
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    format.await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert!(servers.next().now_or_never().is_none());
}

#[gpui::test(iterations = 10)]
async fn test_runtime_code_action_waits_for_its_originating_server(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let requests = Arc::new(AtomicUsize::new(0));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                    lsp::CodeActionOptions {
                        resolve_provider: Some(true),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let requests = requests.clone();
                move |server| {
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>(
                        move |action, _| {
                            requests.fetch_add(1, Ordering::SeqCst);
                            async move { Ok(action) }
                        },
                    );
                }
            })),
            ..Default::default()
        },
    );
    let starts = Arc::new(AtomicUsize::new(0));
    let (release, wait) = futures::channel::oneshot::channel();
    let wait = Arc::new(Mutex::new(Some(wait)));
    let mut optional_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "optional-server",
            capabilities: lsp::ServerCapabilities {
                code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                    lsp::CodeActionOptions {
                        resolve_provider: Some(true),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let starts = starts.clone();
                let requests = requests.clone();
                move |server| {
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>(
                        move |action, _| {
                            requests.fetch_add(1, Ordering::SeqCst);
                            async move { Ok(action) }
                        },
                    );
                    if starts.fetch_add(1, Ordering::SeqCst) == 1 {
                        let wait = wait.clone();
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            move |_, _| {
                                let wait = wait.lock().take().unwrap();
                                async move {
                                    wait.await.unwrap();
                                    Ok(lsp::InitializeResult {
                                        capabilities: lsp::ServerCapabilities {
                                            code_action_provider: Some(
                                                lsp::CodeActionProviderCapability::Options(
                                                    lsp::CodeActionOptions {
                                                        resolve_provider: Some(true),
                                                        ..Default::default()
                                                    },
                                                ),
                                            ),
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                }
                            },
                        );
                    }
                }
            })),
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut optional = optional_servers.next().await.unwrap();
    optional
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));

    let _foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let mut resumed = servers.next().await.unwrap();
    resumed
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut pending = optional_servers.next().await.unwrap();
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    let range = buffer.read_with(cx, |buffer, _| {
        buffer.anchor_before(0)..buffer.anchor_after(3)
    });
    let action = project::CodeAction {
        server_id: pending.server.server_id(),
        range,
        lsp_action: project::LspAction::Action(Box::new(lsp::CodeAction {
            title: "Fix".into(),
            data: Some(json!({ "resolve": true })),
            ..Default::default()
        })),
        resolved: false,
    };
    let mut stale_action = action.clone();
    stale_action.server_id = optional.server.server_id();
    let stale_result = project
        .update(cx, |project, cx| {
            project.apply_code_action(buffer.clone(), stale_action, false, cx)
        })
        .await;
    assert!(
        stale_result
            .unwrap_err()
            .to_string()
            .contains("no longer available")
    );
    let mut apply = project.update(cx, |project, cx| {
        project.apply_code_action(buffer.clone(), action, false, cx)
    });
    cx.run_until_parked();
    assert!((&mut apply).now_or_never().is_none());
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    release.send(()).unwrap();
    pending
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    apply.await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert!(servers.next().now_or_never().is_none());
}

#[gpui::test(iterations = 10)]
async fn test_runtime_definitions_wait_for_all_capable_servers(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let requests = Arc::new(AtomicUsize::new(0));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let requests = requests.clone();
                move |server| {
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::GotoDefinition, _, _>(
                        move |_, _| {
                            requests.fetch_add(1, Ordering::SeqCst);
                            async move { Ok(None) }
                        },
                    );
                }
            })),
            ..Default::default()
        },
    );
    let starts = Arc::new(AtomicUsize::new(0));
    let (release, wait) = futures::channel::oneshot::channel();
    let wait = Arc::new(Mutex::new(Some(wait)));
    let mut optional_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "optional-server",
            capabilities: lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let starts = starts.clone();
                let requests = requests.clone();
                move |server| {
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::GotoDefinition, _, _>(
                        move |_, _| {
                            requests.fetch_add(1, Ordering::SeqCst);
                            async move { Ok(None) }
                        },
                    );
                    if starts.fetch_add(1, Ordering::SeqCst) == 1 {
                        let wait = wait.clone();
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            move |_, _| {
                                let wait = wait.lock().take().unwrap();
                                async move {
                                    wait.await.unwrap();
                                    Ok(lsp::InitializeResult {
                                        capabilities: lsp::ServerCapabilities {
                                            definition_provider: Some(lsp::OneOf::Left(true)),
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                }
                            },
                        );
                    }
                }
            })),
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut optional = optional_servers.next().await.unwrap();
    optional
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));

    let _foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let mut resumed = servers.next().await.unwrap();
    resumed
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut pending = optional_servers.next().await.unwrap();
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    let mut definitions = project.update(cx, |project, cx| project.definitions(&buffer, 3, cx));
    cx.run_until_parked();
    assert!((&mut definitions).now_or_never().is_none());
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    release.send(()).unwrap();
    pending
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    definitions.await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert!(servers.next().now_or_never().is_none());
}

#[gpui::test(iterations = 10)]
async fn test_runtime_lease_reacquired_during_shutdown(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp("Rust", FakeLspAdapter::default());
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (_buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let (release, wait) = futures::channel::oneshot::channel();
    let mut wait = Some(wait);
    let (shutdown_started, shutdown_entered) = futures::channel::oneshot::channel();
    let mut shutdown_started = Some(shutdown_started);
    let mut shutdowns = server.set_request_handler::<lsp::request::Shutdown, _, _>(move |_, _| {
        let wait = wait.take().unwrap();
        shutdown_started.take().unwrap().send(()).unwrap();
        async move {
            wait.await.unwrap();
            Ok(())
        }
    });
    drop(foreground);
    shutdown_entered.await.unwrap();
    cx.run_until_parked();
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    cx.run_until_parked();
    assert!(servers.next().now_or_never().is_none());
    release.send(()).unwrap();
    shutdowns.next().await.unwrap();
    let _resumed = servers.next().await.unwrap();
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
}

#[gpui::test(iterations = 10)]
async fn test_runtime_lease_keeps_pending_editor_requests_alive(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Left(true)),
                document_formatting_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let (finish_rename, rename_wait) = futures::channel::oneshot::channel();
    let mut rename_wait = Some(rename_wait);
    server.set_request_handler::<lsp::request::Rename, _, _>(move |_, _| {
        let wait = rename_wait.take().unwrap();
        async move {
            wait.await.unwrap();
            Ok(None)
        }
    });
    let (finish_format, format_wait) = futures::channel::oneshot::channel();
    let mut format_wait = Some(format_wait);
    server.set_request_handler::<lsp::request::Formatting, _, _>(move |_, _| {
        let wait = format_wait.take().unwrap();
        async move {
            wait.await.unwrap();
            Ok(None)
        }
    });
    let mut shutdowns = server
        .set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| futures::future::ready(Ok(())));
    let rename = project.update(cx, |project, cx| {
        project.perform_rename(buffer.clone(), 3, "renamed".into(), None, cx)
    });
    let format = project.update(cx, |project, cx| {
        project.format(
            [buffer.clone()].into_iter().collect(),
            LspFormatTarget::Buffers,
            true,
            FormatTrigger::Save,
            cx,
        )
    });
    cx.run_until_parked();
    drop(foreground);
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!(shutdowns.next().now_or_never().is_none());
    finish_rename.send(()).unwrap();
    rename.await.unwrap();
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!(shutdowns.next().now_or_never().is_none());
    finish_format.send(()).unwrap();
    format.await.unwrap();
    shutdowns.next().await.unwrap();
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
}

#[gpui::test(iterations = 10)]
async fn test_runtime_lease_waits_for_resumed_server_initialization(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let starts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let completion_position = Arc::new(Mutex::new(None));
    let (initialized, initialize_wait) = futures::channel::oneshot::channel();
    let initialize_wait = Arc::new(Mutex::new(Some(initialize_wait)));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                rename_provider: Some(lsp::OneOf::Left(true)),
                completion_provider: Some(Default::default()),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let starts = starts.clone();
                let requests = requests.clone();
                let completion_position = completion_position.clone();
                move |server| {
                    if starts.fetch_add(1, Ordering::SeqCst) > 0 {
                        let initialize_wait = initialize_wait.clone();
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            move |_, _| {
                                let wait = initialize_wait.lock().take().unwrap();
                                async move {
                                    wait.await.unwrap();
                                    Ok(lsp::InitializeResult {
                                        capabilities: lsp::ServerCapabilities {
                                            rename_provider: Some(lsp::OneOf::Left(true)),
                                            completion_provider: Some(Default::default()),
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                }
                            },
                        );
                    }
                    let requests = requests.clone();
                    let completion_position = completion_position.clone();
                    server.set_request_handler::<lsp::request::Completion, _, _>(
                        move |params, _| {
                            *completion_position.lock() =
                                Some(params.text_document_position.position);
                            async move { Ok(None) }
                        },
                    );
                    server.set_request_handler::<lsp::request::Rename, _, _>(move |_, _| {
                        requests.fetch_add(1, Ordering::SeqCst);
                        async move { Ok(None) }
                    });
                }
            })),
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    let rename = project.update(cx, |project, cx| {
        project.perform_rename(buffer.clone(), 3, "renamed".into(), None, cx)
    });
    cx.run_until_parked();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    // A request made while the server is waking must follow edits above it.
    let mut completions = project.update(cx, |project, cx| {
        project.completions(&buffer, 3, project::DEFAULT_COMPLETION_CONTEXT, cx)
    });
    cx.run_until_parked();
    assert!((&mut completions).now_or_never().is_none());
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// inserted\n")], None, cx)
    });
    initialized.send(()).unwrap();
    completions.await.unwrap();
    assert_eq!(*completion_position.lock(), Some(lsp::Position::new(1, 3)));
    rename.await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
}

#[gpui::test(iterations = 10)]
async fn test_signature_help_holds_runtime_lease_through_initialization_and_response(
    cx: &mut TestAppContext,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let starts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let (initialized, initialize_wait) = futures::channel::oneshot::channel();
    let initialize_wait = Arc::new(Mutex::new(Some(initialize_wait)));
    let (respond, response_wait) = futures::channel::oneshot::channel();
    let response_wait = Arc::new(Mutex::new(Some(response_wait)));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                signature_help_provider: Some(lsp::SignatureHelpOptions::default()),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let starts = starts.clone();
                let requests = requests.clone();
                move |server| {
                    if starts.fetch_add(1, Ordering::SeqCst) > 0 {
                        let initialize_wait = initialize_wait.clone();
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            move |_, _| {
                                let wait = initialize_wait.lock().take().unwrap();
                                async move {
                                    wait.await.unwrap();
                                    Ok(lsp::InitializeResult {
                                        capabilities: lsp::ServerCapabilities {
                                            signature_help_provider: Some(
                                                lsp::SignatureHelpOptions::default(),
                                            ),
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                }
                            },
                        );
                    }
                    let requests = requests.clone();
                    let response_wait = response_wait.clone();
                    server.set_request_handler::<lsp::request::SignatureHelpRequest, _, _>(
                        move |_, _| {
                            requests.fetch_add(1, Ordering::SeqCst);
                            let wait = response_wait.lock().take().unwrap();
                            async move {
                                wait.await.unwrap();
                                Ok(Some(lsp::SignatureHelp {
                                    signatures: vec![lsp::SignatureInformation {
                                        label: "main()".into(),
                                        documentation: None,
                                        parameters: None,
                                        active_parameter: None,
                                    }],
                                    active_signature: None,
                                    active_parameter: None,
                                }))
                            }
                        },
                    );
                }
            })),
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let resumed = servers.next().await.unwrap();
    let mut shutdowns =
        resumed.set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| async { Ok(()) });
    cx.run_until_parked();
    let mut help = project.update(cx, |project, cx| project.signature_help(&buffer, 3, cx));
    drop(foreground);
    cx.run_until_parked();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!((&mut help).now_or_never().is_none());
    initialized.send(()).unwrap();
    cx.run_until_parked();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!(shutdowns.next().now_or_never().is_none());
    assert!((&mut help).now_or_never().is_none());
    respond.send(()).unwrap();
    assert_eq!(help.await.unwrap().len(), 1);
    shutdowns.next().await.unwrap();
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
}

#[gpui::test(iterations = 10)]
async fn test_cancelled_signature_help_releases_runtime_lease(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                signature_help_provider: Some(lsp::SignatureHelpOptions::default()),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let (started, request_started) = futures::channel::oneshot::channel();
    let mut started = Some(started);
    server.set_request_handler::<lsp::request::SignatureHelpRequest, _, _>(move |_, _| {
        started.take().unwrap().send(()).unwrap();
        futures::future::pending()
    });
    let mut shutdowns =
        server.set_request_handler::<lsp::request::Shutdown, _, _>(|_, _| async { Ok(()) });
    let help = project.update(cx, |project, cx| project.signature_help(&buffer, 3, cx));
    request_started.await.unwrap();
    drop(foreground);
    cx.run_until_parked();
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!(shutdowns.next().now_or_never().is_none());
    drop(help);
    shutdowns.next().await.unwrap();
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
}

#[gpui::test(iterations = 10)]
async fn test_runtime_requests_wait_for_capable_servers_and_workspace_symbols(
    cx: &mut TestAppContext,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let starts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let (initialized, initialize_wait) = futures::channel::oneshot::channel();
    let initialize_wait = Arc::new(Mutex::new(Some(initialize_wait)));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            initializer: Some(Box::new({
                let starts = starts.clone();
                let requests = requests.clone();
                move |server| {
                    if starts.fetch_add(1, Ordering::SeqCst) > 0 {
                        let initialize_wait = initialize_wait.clone();
                        server.set_request_handler::<lsp::request::Initialize, _, _>(
                            move |_, _| {
                                let wait = initialize_wait.lock().take().unwrap();
                                async move {
                                    wait.await.unwrap();
                                    Ok(lsp::InitializeResult {
                                        capabilities: lsp::ServerCapabilities {
                                            definition_provider: Some(lsp::OneOf::Left(true)),
                                            workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                                            ..Default::default()
                                        },
                                        ..Default::default()
                                    })
                                }
                            },
                        );
                    }
                    let requests = requests.clone();
                    server.set_request_handler::<lsp::request::GotoDefinition, _, _>(
                        move |_, _| {
                            requests.fetch_add(1, Ordering::SeqCst);
                            async move { Ok(None) }
                        },
                    );
                    server.set_request_handler::<lsp::request::WorkspaceSymbolRequest, _, _>(
                        |_, _| async move { Ok(None) },
                    );
                }
            })),
            ..Default::default()
        },
    );
    let mut incapable_servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            name: "incapable",
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let mut server = servers.next().await.unwrap();
    server
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    let mut incapable = incapable_servers.next().await.unwrap();
    incapable
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    drop(foreground);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    let mut definitions = project.update(cx, |project, cx| project.definitions(&buffer, 3, cx));
    let mut symbols = project.update(cx, |project, cx| project.symbols("main", cx));
    let mut incapable = incapable_servers.next().await.unwrap();
    incapable
        .receive_notification::<lsp::notification::DidOpenTextDocument>()
        .await;
    cx.run_until_parked();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert!(!project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    assert!((&mut definitions).now_or_never().is_none());
    assert!((&mut symbols).now_or_never().is_none());
    initialized.send(()).unwrap();
    definitions.await.unwrap();
    symbols.await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
}

#[gpui::test(iterations = 10)]
async fn test_suspension_discards_late_server_startup(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/runtime"), json!({ "main.rs": "fn main() {}" }))
        .await;
    let project = Project::test(fs, [path!("/runtime").as_ref()], cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.add(rust_lang());
    let (release, wait) = futures::channel::oneshot::channel();
    let wait = Arc::new(Mutex::new(Some(wait)));
    let mut servers = languages.register_fake_lsp(
        "Rust",
        FakeLspAdapter {
            initializer: Some(Box::new(move |server| {
                let wait = wait.clone();
                server.set_request_handler::<lsp::request::Initialize, _, _>(move |_, _| {
                    let wait = wait.lock().take().unwrap();
                    async move {
                        wait.await.unwrap();
                        Ok(lsp::InitializeResult::default())
                    }
                });
            })),
            ..Default::default()
        },
    );
    let foreground = project.update(cx, |project, cx| project.acquire_runtime_lease(cx));
    let (buffer, _handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/runtime/main.rs"), cx)
        })
        .await
        .unwrap();
    let server = servers.next().await.unwrap();
    let server_id = server.server.server_id();
    let store = project.read_with(cx, |project, _| project.lsp_store());
    // Keep a startup waiter alive so shutdown cannot cancel initialization before it finishes.
    let definitions = store.update(cx, |store, cx| {
        store.definitions(&buffer, Default::default(), cx)
    });
    cx.run_until_parked();
    drop(foreground);
    cx.run_until_parked();
    release.send(()).unwrap();
    definitions.await.unwrap();
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| project.runtime_is_suspended(cx)));
    project.read_with(cx, |project, cx| {
        let store = project.lsp_store();
        let store = store.read(cx);
        assert!(store.language_server_for_id(server_id).is_none());
        assert!(store.language_server_statuses().next().is_none());
    });
}
