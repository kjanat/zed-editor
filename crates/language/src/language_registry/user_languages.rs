mod tree;

use super::*;
use collections::{BTreeMap, BTreeSet};
use futures::StreamExt as _;
use std::{sync::Weak, time::Duration};
use tree::{TreeRuntime, WatchedFileSystem};
use tree_fucker::{
    Config, Entry, EntryKind, LoadDepth, MetadataFields, PathChange, RelativePath, Snapshot, Tree,
    UpdateEvent,
};
use util::ResultExt as _;

const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

impl LanguageRegistry {
    /// Watch the per-user languages directory for the lifetime of this registry.
    /// The headless server needs file matching and settings but can skip parsers.
    pub fn watch_user_languages(
        self: &Arc<Self>,
        fs: Arc<dyn fs::Fs>,
        directory: PathBuf,
        load_grammars: bool,
    ) {
        let mut watch = self.user_language_watch.lock();
        if watch.is_some() {
            return;
        }
        let (stop, stopped) = oneshot::channel();
        *watch = Some(stop);
        drop(watch);
        let languages = UserLanguages {
            registry: Arc::downgrade(self),
            directory,
            load_grammars,
            definitions: BTreeMap::new(),
            failed: BTreeSet::new(),
        };
        let runtime = TreeRuntime(self.executor.clone());
        self.executor
            .spawn(async move {
                if let Err(error) = languages.watch(fs, runtime, stopped).await {
                    log::error!("watching user languages: {error:#}");
                }
            })
            .detach();
    }
}

struct UserLanguages {
    registry: Weak<LanguageRegistry>,
    directory: PathBuf,
    load_grammars: bool,
    definitions: BTreeMap<RelativePath, Definition>,
    failed: BTreeSet<RelativePath>,
}

struct Definition {
    name: LanguageName,
    grammar: Option<Arc<str>>,
    config: Entry,
    wasm: Option<Entry>,
    queries: Vec<(QueryFile, Entry)>,
    linked_queries: BTreeMap<RelativePath, String>,
}

impl UserLanguages {
    async fn watch(
        mut self,
        fs: Arc<dyn fs::Fs>,
        runtime: TreeRuntime,
        mut stopped: oneshot::Receiver<()>,
    ) -> Result<()> {
        std::fs::create_dir_all(&self.directory)?;
        let (hints, watcher) = fs.watch(&self.directory, Duration::from_millis(100)).await;
        let disk = Arc::new(WatchedFileSystem::new(watcher));
        let policy = Arc::new(LoadDepth { depth: 2 });
        let config = Config {
            metadata_fields: MetadataFields {
                modified: true,
                size: true,
                ..MetadataFields::NONE
            },
            fixed_interval: Some(RECONCILE_INTERVAL),
            ..Default::default()
        };
        let executor = runtime.0.clone();
        let runtime = Arc::new(runtime);
        // Each GPUI test has a separate simulated clock and scheduler. Sharing
        // reservations would wake tasks on the wrong test's thread.
        let (tree, mut updates) = if fs.is_fake() {
            Tree::open_outside_host_governor(
                disk.clone(),
                self.directory.clone(),
                policy,
                config,
                runtime,
                tree_fucker::HostGovernor::independent(&Default::default()),
            )
            .await?
        } else {
            Tree::open(
                disk.clone(),
                self.directory.clone(),
                policy,
                config,
                runtime,
            )
            .await?
        };

        // Apply startup as a single snapshot. A degraded scan can still contain
        // usable definitions, and the tree keeps retrying the missing directories.
        tree.initial_scan_complete().await.log_err();
        let snapshot = tree.snapshot();
        let initial_version = snapshot.version();
        self.apply(&snapshot, None);
        drop(snapshot);
        let mut hints = hints.fuse();
        let mut retry = executor.timer(RECONCILE_INTERVAL).fuse();
        loop {
            futures::select_biased! {
                _ = stopped => break,
                event = updates.next().fuse() => match event {
                    Some(Ok(UpdateEvent::Delta(update))) if update.snapshot.version() > initial_version => {
                        self.apply(&update.snapshot, Some(&update.changes));
                    }
                    Some(Ok(UpdateEvent::Reset { snapshot, .. })) if snapshot.version() > initial_version => {
                        self.apply(&snapshot, None);
                    }
                    Some(Ok(UpdateEvent::Terminal { .. })) | None => break,
                    Some(Err(error)) => {
                        log::error!("user language tree stopped: {error:?}");
                        break;
                    }
                    _ => {}
                },
                _ = retry => {
                    // Permissions and symlink targets can change without a tree delta.
                    let mut paths = self.failed.clone();
                    for (path, definition) in &self.definitions {
                        if !definition.linked_queries.is_empty() {
                            paths.insert(path.clone());
                        }
                    }
                    if !paths.is_empty() {
                        self.apply_directories(&tree.snapshot(), paths);
                    }
                    retry = executor.timer(RECONCILE_INTERVAL).fuse();
                },
                batch = hints.select_next_some() => disk.hint(&self.directory, batch),
            }
        }
        tree.shutdown().await?;
        Ok(())
    }

    fn apply(&mut self, snapshot: &Snapshot, changes: Option<&[PathChange]>) {
        let mut directories = BTreeSet::new();
        if let Some(changes) = changes {
            for change in changes {
                let mut include = |path: &RelativePath| match path.depth() {
                    1 => {
                        directories.insert(path.clone());
                    }
                    2 => {
                        directories.extend(path.parent());
                    }
                    _ => {}
                };
                include(change.path());
                if let PathChange::Renamed { old_path, .. } = change {
                    include(old_path);
                }
            }
        } else {
            directories.extend(self.definitions.keys().cloned());
            directories.extend(self.failed.iter().cloned());
            if let Some(root) = snapshot.root() {
                directories.extend(
                    snapshot
                        .children(root.id)
                        .filter(|entry| entry.is_directory())
                        .map(|entry| entry.path.clone()),
                );
            }
        }

        self.apply_directories(snapshot, directories);
    }

    fn apply_directories(&mut self, snapshot: &Snapshot, directories: BTreeSet<RelativePath>) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        // Unregister removals first, so a renamed folder can keep its language name.
        let mut pending = Vec::new();
        for path in directories {
            let folder = snapshot.get(&path).filter(|entry| entry.is_directory());
            if folder.is_some_and(|entry| !entry.is_loaded()) {
                continue;
            }
            if let Some(folder) = folder
                && let Some(config) =
                    snapshot.child_by_name(folder.id, OsStr::new(LanguageConfig::FILE_NAME))
            {
                pending.push((folder, config));
            } else {
                self.failed.remove(&path);
                let Some(old) = self.definitions.remove(&path) else {
                    continue;
                };
                let mut state = registry.state.write();
                state.remove_user_language(&old.name);
                state.reload_count += 1;
                state.version += 1;
                *state.subscription.0.borrow_mut() = ();
            }
        }
        for (folder, config) in pending {
            match self.update(&registry, snapshot, folder, config) {
                Ok(()) => {
                    self.failed.remove(&folder.path);
                }
                Err(error) => {
                    if self.failed.insert(folder.path.clone()) {
                        log::error!(
                            "loading {}: {error:#}",
                            config.path.under(&self.directory).display()
                        );
                    }
                }
            }
        }
    }

    fn update(
        &mut self,
        registry: &LanguageRegistry,
        snapshot: &Snapshot,
        folder: &Entry,
        config_entry: &Entry,
    ) -> Result<()> {
        let old = self.definitions.get(&folder.path);
        let child = |name: &str| snapshot.child_by_name(folder.id, OsStr::new(name));
        let queries = || {
            QueryFiles::all()
                .query_files()
                .filter_map(|query| Some((query, child(query.file_name())?.clone())))
                .collect::<Vec<_>>()
        };
        if let Some(old) = old
            && old.config == *config_entry
            && old.grammar.as_ref().is_none_or(|name| {
                old.wasm.as_ref() == child(&format!("{name}.wasm")) && old.queries == queries()
            })
        {
            let mut changed = false;
            for (path, previous) in &old.linked_queries {
                if std::fs::read_to_string(path.under(&self.directory))? != *previous {
                    changed = true;
                    break;
                }
            }
            if !changed {
                return Ok(());
            }
        }

        let mut config = LanguageConfig::load(config_entry.path.under(&self.directory))?;
        anyhow::ensure!(
            !config.name.as_ref().trim().is_empty(),
            "missing language name"
        );
        if !self.load_grammars {
            config.grammar = None;
        }
        let origin = LanguageOrigin::User(config.name.clone());
        let mut definition = Definition {
            name: config.name.clone(),
            grammar: config.grammar.clone(),
            config: config_entry.clone(),
            wasm: None,
            queries: Vec::new(),
            linked_queries: BTreeMap::new(),
        };
        let mut local = None;
        let mut files = Vec::new();
        let parser = if let Some(name) = &config.grammar {
            anyhow::ensure!(
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')),
                "expected a grammar name, got {name:?}"
            );
            definition.queries = queries();
            for (query, entry) in &definition.queries {
                let contents = std::fs::read_to_string(entry.path.under(&self.directory))?;
                if entry.kind() == EntryKind::Symlink {
                    definition
                        .linked_queries
                        .insert(entry.path.clone(), contents.clone());
                }
                files.push(QueryFileContents::new(*query, contents.into()));
            }
            if let Some(wasm) = child(&format!("{name}.wasm")) {
                let key = GrammarKey {
                    name: name.clone(),
                    origin: origin.clone(),
                };
                let path = wasm.path.under(&self.directory);
                let cached = if old.and_then(|old| old.wasm.as_ref()) == Some(wasm)
                    && let Some(AvailableGrammar::Loaded(_, parser)) =
                        registry.state.read().grammars.get(&key)
                {
                    Some(parser.clone())
                } else {
                    None
                };
                let parser = match cached {
                    Some(parser) => parser,
                    None => load_wasm_grammar(&path)?,
                };
                local = Some((key, AvailableGrammar::Loaded(path, parser.clone())));
                definition.wasm = Some(wasm.clone());
                Some(parser)
            } else {
                let key = GrammarKey {
                    name: name.clone(),
                    origin: LanguageOrigin::Native,
                };
                let state = registry.state.read();
                let Some(AvailableGrammar::Native(parser)) = state.grammars.get(&key) else {
                    anyhow::bail!("missing grammar {name}.wasm");
                };
                Some(parser.clone())
            }
        } else {
            None
        };

        // Validate before replacing the working language. Freeze the same query
        // sources for registry reloads while a subsequent edit is invalid.
        let queries = LanguageQueries::from_files(files);
        let language =
            Arc::new(Language::new(config.clone(), parser).with_queries(queries.clone())?);
        let mut state = registry.state.write();
        if let Some(id) = state.available_languages.find_by_name(config.name.as_ref()) {
            anyhow::ensure!(
                old.is_some_and(
                    |old| state.available_languages.find_by_name(old.name.as_ref()) == Some(id)
                ),
                "language {} is already registered",
                config.name
            );
        }
        if let Some(old) = old {
            state.remove_user_language(&old.name);
        }
        if let Some((key, grammar)) = local {
            state.grammars.insert(key, grammar);
        }
        state.available_languages.add(AvailableLanguage {
            id: language.id(),
            name: config.name.clone(),
            grammar: config.grammar.clone(),
            matcher: config.matcher.clone(),
            hidden: config.hidden,
            manifest_name: None,
            load: Arc::new(move || {
                futures::future::ready(Ok(LoadedLanguage {
                    config: config.clone(),
                    queries: queries.clone(),
                    context_provider: None,
                    toolchain_provider: None,
                    manifest_name: None,
                }))
                .boxed()
            }),
            loaded: true,
            origin,
        });
        state.reload_count += 1;
        state.add(language);
        self.definitions.insert(folder.path.clone(), definition);
        Ok(())
    }
}

impl LanguageRegistryState {
    fn remove_user_language(&mut self, name: &LanguageName) {
        if let Some(id) = self.available_languages.find_by_name(name.as_ref()) {
            self.language_load_errors.remove(&id);
            self.languages.retain(|language| language.id() != id);
        }
        self.available_languages.remove_user_language(name);
        self.language_settings.languages.0.remove(name.as_ref());
        self.grammars
            .retain(|key, _| !matches!(&key.origin, LanguageOrigin::User(user) if user == name));
    }
}
