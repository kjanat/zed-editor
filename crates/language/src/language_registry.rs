use crate::available_languages::{AvailableLanguage, LanguageOrigin};
use crate::{
    CachedLspAdapter, File, Language, LanguageConfig, LanguageId, LanguageMatcher,
    LanguageServerName, LspAdapter, ManifestName, PLAIN_TEXT, ToolchainLister,
    available_languages::AvailableLanguages, language_settings::all_language_settings,
    task_context::ContextProvider, with_parser,
};
use anyhow::{Context as _, Result, anyhow};
use collections::{FxHashMap, HashMap, HashSet, hash_map};
pub use language_core::{
    BinaryStatus, LanguageName, LanguageQueries, LanguageServerStatusUpdate, QueryFile,
    QueryFileContents, QueryFiles, ServerHealth,
};
use settings::{AllLanguageSettingsContent, LanguageSettingsContent};

use futures::{
    Future,
    channel::{mpsc, oneshot},
    future::{BoxFuture, FutureExt as _},
};
use globset::GlobSet;
use gpui::{App, BackgroundExecutor, EntityId, Subscription, Task};
use lsp::LanguageServerId;
use parking_lot::{Mutex, RwLock};
use postage::watch;
use smallvec::SmallVec;

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
};
use text::Rope;
use theme::Theme;

use util::post_inc;

mod user_languages;

pub struct LanguageRegistry {
    state: RwLock<LanguageRegistryState>,
    language_server_download_dir: Option<Arc<Path>>,
    executor: BackgroundExecutor,
    lsp_binary_status_tx: ServerStatusSender,
    user_language_watch: Mutex<Option<oneshot::Sender<()>>>,
}

/// A language to register with [`LanguageRegistry::update_extension_languages`].
pub struct LanguageRegistration {
    pub extension_id: Arc<str>,
    pub name: LanguageName,
    pub grammar_name: Option<Arc<str>>,
    pub matcher: Arc<LanguageMatcher>,
    pub hidden: bool,
    pub load: LanguageLoader,
}

/// Whether a [`LanguageRegistration`] passed to
/// [`LanguageRegistry::update_extension_languages`] took effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageRegistrationStatus {
    Registered,
    /// A language with the same name is registered outside of extensions.
    Rejected,
}

impl LanguageRegistrationStatus {
    pub fn is_registered(self) -> bool {
        self == Self::Registered
    }
}

/// The outcome of [`LanguageRegistry::update_extension_languages`].
#[derive(Debug, Default)]
pub struct ExtensionLanguagesUpdateOutcome {
    removed: Vec<LanguageName>,
    registrations: SmallVec<[LanguageRegistrationStatus; 8]>,
}

impl ExtensionLanguagesUpdateOutcome {
    /// An outcome in which nothing was removed and every registration was rejected.
    pub fn rejected(registration_count: usize) -> Self {
        Self {
            removed: Vec::new(),
            registrations: SmallVec::from_elem(
                LanguageRegistrationStatus::Rejected,
                registration_count,
            ),
        }
    }

    /// The extension languages that were removed from the registry.
    pub fn removed(&self) -> &[LanguageName] {
        &self.removed
    }

    /// The status of each registration, in the order they were passed.
    pub fn registrations(&self) -> &[LanguageRegistrationStatus] {
        &self.registrations
    }
}

struct LanguageRegistryState {
    next_language_server_id: usize,
    languages: Vec<Arc<Language>>,
    language_settings: AllLanguageSettingsContent,
    available_languages: AvailableLanguages,
    grammars: HashMap<GrammarKey, AvailableGrammar>,
    lsp_adapters: HashMap<LanguageName, Vec<Arc<CachedLspAdapter>>>,
    all_lsp_adapters: HashMap<LanguageServerName, Arc<CachedLspAdapter>>,
    available_lsp_adapters:
        HashMap<LanguageServerName, Arc<dyn Fn() -> Arc<CachedLspAdapter> + 'static + Send + Sync>>,
    loading_languages: HashMap<LanguageId, Vec<oneshot::Sender<Result<Arc<Language>>>>>,
    language_load_errors: HashMap<LanguageId, Arc<str>>,
    subscription: (watch::Sender<()>, watch::Receiver<()>),
    theme: Option<Arc<Theme>>,
    version: usize,
    reload_count: usize,

    #[cfg(any(test, feature = "test-support"))]
    fake_server_entries: HashMap<LanguageServerName, FakeLanguageServerEntry>,
}

#[cfg(any(test, feature = "test-support"))]
pub struct FakeLanguageServerEntry {
    pub capabilities: lsp::ServerCapabilities,
    pub initializer: Option<Box<dyn 'static + Send + Sync + Fn(&mut lsp::FakeLanguageServer)>>,
    pub tx: futures::channel::mpsc::UnboundedSender<lsp::FakeLanguageServer>,
    pub _server: Option<lsp::FakeLanguageServer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GrammarKey {
    name: Arc<str>,
    origin: LanguageOrigin,
}

enum AvailableGrammar {
    Native(tree_sitter::Language),
    Loaded(#[allow(unused)] PathBuf, tree_sitter::Language),
    Loading(
        Arc<()>,
        Vec<oneshot::Sender<Result<tree_sitter::Language, Arc<anyhow::Error>>>>,
    ),
    Unloaded(PathBuf),
    LoadFailed(Arc<anyhow::Error>),
}

#[derive(Debug)]
pub struct LanguageNotFound;

impl std::fmt::Display for LanguageNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "language not found")
    }
}

type ServerStatus = (Option<EntityId>, LanguageServerName, BinaryStatus);

#[derive(Clone, Default)]
struct ServerStatusSender {
    state: Arc<Mutex<ServerStatusSenderState>>,
}

#[derive(Default)]
struct ServerStatusSenderState {
    next_subscription_id: usize,
    txs: HashMap<usize, mpsc::UnboundedSender<ServerStatus>>,
}

pub struct LoadedLanguage {
    pub config: LanguageConfig,
    pub queries: LanguageQueries,
    pub context_provider: Option<Arc<dyn ContextProvider>>,
    pub toolchain_provider: Option<Arc<dyn ToolchainLister>>,
    pub manifest_name: Option<ManifestName>,
}

pub type LanguageLoader =
    Arc<dyn Fn() -> BoxFuture<'static, Result<LoadedLanguage>> + Send + Sync + 'static>;

impl LanguageRegistry {
    pub fn new(executor: BackgroundExecutor) -> Self {
        let this = Self {
            state: RwLock::new(LanguageRegistryState {
                next_language_server_id: 0,
                languages: Vec::new(),
                available_languages: AvailableLanguages::default(),
                grammars: Default::default(),
                language_settings: Default::default(),
                loading_languages: Default::default(),
                language_load_errors: Default::default(),
                lsp_adapters: Default::default(),
                all_lsp_adapters: Default::default(),
                available_lsp_adapters: HashMap::default(),
                subscription: watch::channel(),
                theme: Default::default(),
                version: 0,
                reload_count: 0,

                #[cfg(any(test, feature = "test-support"))]
                fake_server_entries: Default::default(),
            }),
            language_server_download_dir: None,
            lsp_binary_status_tx: Default::default(),
            user_language_watch: Mutex::default(),
            executor,
        };
        this.add(PLAIN_TEXT.clone());
        this
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test(executor: BackgroundExecutor) -> Self {
        let mut this = Self::new(executor);
        this.language_server_download_dir = Some(Path::new("/the-download-dir").into());
        this
    }

    /// Clears out all of the loaded languages and reload them from scratch.
    pub fn reload(&self) {
        self.state.write().reload();
    }

    /// Reorders the list of language servers for the given language.
    ///
    /// Uses the provided list of ordered [`CachedLspAdapters`] as the desired order.
    ///
    /// Any existing language servers not present in `ordered_lsp_adapters` will be
    /// appended to the end.
    pub fn reorder_language_servers(
        &self,
        language: &LanguageName,
        ordered_lsp_adapters: Vec<Arc<CachedLspAdapter>>,
    ) {
        self.state
            .write()
            .reorder_language_servers(language, ordered_lsp_adapters);
    }

    /// Removes the specified extension languages and the grammars owned by the given extensions.
    pub fn remove_languages(
        &self,
        languages_to_remove: &[LanguageName],
        extensions_to_remove: &[Arc<str>],
    ) {
        self.update_extension_languages(languages_to_remove, extensions_to_remove, Vec::new());
    }

    pub fn remove_lsp_adapter(&self, language_name: &LanguageName, name: &LanguageServerName) {
        let mut state = self.state.write();
        if let Some(adapters) = state.lsp_adapters.get_mut(language_name) {
            adapters.retain(|adapter| &adapter.name != name)
        }
        state.all_lsp_adapters.remove(name);
        state.available_lsp_adapters.remove(name);

        state.version += 1;
        state.reload_count += 1;
        *state.subscription.0.borrow_mut() = ();
    }

    #[cfg(any(feature = "test-support", test))]
    pub fn register_test_language(&self, config: LanguageConfig) {
        self.register_language(
            config.name.clone(),
            config.grammar.clone(),
            config.matcher.clone(),
            config.hidden,
            None,
            Arc::new(move || {
                let config = config.clone();
                async move {
                    Ok(LoadedLanguage {
                        config,
                        queries: Default::default(),
                        toolchain_provider: None,
                        context_provider: None,
                        manifest_name: None,
                    })
                }
                .boxed()
            }),
        )
    }

    /// Registers an available language server adapter.
    ///
    /// The language server is registered under the language server name, but
    /// not bound to a particular language.
    ///
    /// When a language wants to load this particular language server, it will
    /// invoke the `load` function.
    pub fn register_available_lsp_adapter(
        &self,
        name: LanguageServerName,
        adapter: Arc<dyn LspAdapter>,
    ) {
        let mut state = self.state.write();

        if adapter.is_extension()
            && let Some(existing_adapter) = state.all_lsp_adapters.get(&name)
            && !existing_adapter.adapter.is_extension()
        {
            log::warn!(
                "not registering extension-provided language server {name:?}, since a builtin language server exists with that name",
            );
            return;
        }

        state.available_lsp_adapters.insert(
            name,
            Arc::new(move || CachedLspAdapter::new(adapter.clone())),
        );
    }

    /// Loads the language server adapter for the language server with the given name.
    pub fn load_available_lsp_adapter(
        &self,
        name: &LanguageServerName,
    ) -> Option<Arc<CachedLspAdapter>> {
        let state = self.state.read();
        let load_lsp_adapter = state.available_lsp_adapters.get(name)?;

        Some(load_lsp_adapter())
    }

    /// Returns the names of all available LSP adapters (registered via `register_available_lsp_adapter`).
    /// These are adapters that are not bound to a specific language but can be enabled via settings.
    pub fn available_lsp_adapter_names(&self) -> Vec<LanguageServerName> {
        self.state
            .read()
            .available_lsp_adapters
            .keys()
            .cloned()
            .collect()
    }

    pub fn register_lsp_adapter(&self, language_name: LanguageName, adapter: Arc<dyn LspAdapter>) {
        let mut state = self.state.write();

        if adapter.is_extension()
            && let Some(existing_adapter) = state.all_lsp_adapters.get(&adapter.name())
            && !existing_adapter.adapter.is_extension()
        {
            log::warn!(
                "not registering extension-provided language server {:?} for language {language_name:?}, since a builtin language server exists with that name",
                adapter.name(),
            );
            return;
        }

        let cached = CachedLspAdapter::new(adapter);
        state
            .lsp_adapters
            .entry(language_name)
            .or_default()
            .push(cached.clone());
        state
            .all_lsp_adapters
            .insert(cached.name.clone(), cached.clone());
        state.version += 1;
        *state.subscription.0.borrow_mut() = ();
    }

    /// Register a fake language server and adapter
    /// The returned channel receives a new instance of the language server every time it is started
    #[cfg(any(feature = "test-support", test))]
    pub fn register_fake_lsp(
        &self,
        language_name: impl Into<LanguageName>,
        mut adapter: crate::FakeLspAdapter,
    ) -> futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer> {
        let adapter_name = LanguageServerName(adapter.name.into());
        let capabilities = adapter.capabilities.clone();
        let initializer = adapter.initializer.take();
        self.register_fake_lsp_adapter(language_name, adapter);
        self.register_fake_lsp_server(adapter_name, capabilities, initializer)
    }

    /// Register a fake lsp adapter (without the language server)
    #[cfg(any(feature = "test-support", test))]
    pub fn register_fake_lsp_adapter(
        &self,
        language_name: impl Into<LanguageName>,
        adapter: crate::FakeLspAdapter,
    ) {
        let language_name = language_name.into();
        let mut state = self.state.write();
        let cached_adapter = CachedLspAdapter::new(Arc::new(adapter));
        state
            .lsp_adapters
            .entry(language_name)
            .or_default()
            .push(cached_adapter.clone());
        state
            .all_lsp_adapters
            .insert(cached_adapter.name(), cached_adapter);
        state.version += 1;
        *state.subscription.0.borrow_mut() = ();
    }

    /// Register a fake language server (without the adapter)
    /// The returned channel receives a new instance of the language server every time it is started
    #[cfg(any(feature = "test-support", test))]
    pub fn register_fake_lsp_server(
        &self,
        lsp_name: LanguageServerName,
        capabilities: lsp::ServerCapabilities,
        initializer: Option<Box<dyn Fn(&mut lsp::FakeLanguageServer) + Send + Sync>>,
    ) -> futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer> {
        let (servers_tx, servers_rx) = futures::channel::mpsc::unbounded();
        self.state.write().fake_server_entries.insert(
            lsp_name,
            FakeLanguageServerEntry {
                tx: servers_tx,
                capabilities,
                initializer,
                _server: None,
            },
        );
        servers_rx
    }

    #[cfg(any(feature = "test-support", test))]
    pub fn register_fake_available_lsp_adapter(
        &self,
        name: impl Into<LanguageServerName>,
        adapter: crate::FakeLspAdapter,
    ) {
        let name = name.into();
        let adapter = Arc::new(adapter);
        let mut state = self.state.write();
        state.available_lsp_adapters.insert(
            name,
            Arc::new(move || CachedLspAdapter::new(adapter.clone())),
        );
    }

    #[cfg(any(feature = "test-support", test))]
    pub fn has_fake_lsp_server(&self, lsp_name: &LanguageServerName) -> bool {
        self.state.read().fake_server_entries.contains_key(lsp_name)
    }

    /// Adds a language to the registry, which can be loaded if needed.
    pub fn register_language(
        &self,
        name: LanguageName,
        grammar_name: Option<Arc<str>>,
        matcher: Arc<LanguageMatcher>,
        hidden: bool,
        manifest_name: Option<ManifestName>,
        load: LanguageLoader,
    ) {
        let state = &mut *self.state.write();

        let previous_id = state
            .available_languages
            .find_by_exact_name(name.as_ref())
            .map(|language| language.id());
        // Native registrations are never rejected, so this is only `None` for extensions.
        let was_loaded = state.available_languages.register(
            name.clone(),
            grammar_name,
            matcher,
            hidden,
            manifest_name,
            load,
            LanguageOrigin::Native,
        );
        if was_loaded == Some(true) {
            state.languages.retain(|language| language.name() != name);
        }
        if let Some(previous_id) = previous_id {
            state.language_load_errors.remove(&previous_id);
        }

        state.version += 1;
        state.reload_count += 1;
        *state.subscription.0.borrow_mut() = ();
    }

    /// Removes and registers extension languages and removes grammars as a single
    /// update, so that observers are only notified once.
    ///
    /// A registration is rejected if a language with the same name is registered
    /// outside of extensions.
    pub fn update_extension_languages(
        &self,
        languages_to_remove: &[LanguageName],
        extensions_to_remove: &[Arc<str>],
        registrations: Vec<LanguageRegistration>,
    ) -> ExtensionLanguagesUpdateOutcome {
        let state = &mut *self.state.write();

        let removed = state
            .available_languages
            .remove_extension_languages(languages_to_remove);
        let mut reloaded = SmallVec::<[LanguageName; 4]>::new();
        let registrations = registrations
            .into_iter()
            .map(|registration| {
                let name = registration.name;
                match state.available_languages.register(
                    name.clone(),
                    registration.grammar_name,
                    registration.matcher,
                    registration.hidden,
                    None,
                    registration.load,
                    LanguageOrigin::Extension(registration.extension_id),
                ) {
                    Some(was_loaded) => {
                        if was_loaded {
                            reloaded.push(name);
                        }
                        LanguageRegistrationStatus::Registered
                    }
                    None => {
                        log::warn!(
                            "not registering extension language {name}: \
                            a language with this name is already registered outside of extensions"
                        );
                        LanguageRegistrationStatus::Rejected
                    }
                }
            })
            .collect::<SmallVec<[LanguageRegistrationStatus; 8]>>();

        state.languages.retain(|language| {
            let name = language.name();
            !removed.contains(&name) && !reloaded.contains(&name)
        });
        state
            .language_load_errors
            .retain(|id, _| state.available_languages.get_language(*id).is_some());
        let previous_grammar_count = state.grammars.len();
        state.grammars.retain(|key, _| {
            !matches!(&key.origin, LanguageOrigin::Extension(id) if extensions_to_remove.contains(id))
        });

        let changed = !removed.is_empty()
            || state.grammars.len() != previous_grammar_count
            || registrations.iter().any(|status| status.is_registered());
        if changed {
            state.version += 1;
            state.reload_count += 1;
            *state.subscription.0.borrow_mut() = ();
        }
        ExtensionLanguagesUpdateOutcome {
            removed,
            registrations,
        }
    }

    /// Adds grammars to the registry. Language configurations reference a grammar by name. The
    /// grammar controls how the source code is parsed.
    pub fn register_native_grammars(
        &self,
        grammars: impl IntoIterator<Item = (impl Into<Arc<str>>, impl Into<tree_sitter::Language>)>,
    ) {
        self.state
            .write()
            .grammars
            .extend(grammars.into_iter().map(|(name, grammar)| {
                (
                    GrammarKey {
                        name: name.into(),
                        origin: LanguageOrigin::Native,
                    },
                    AvailableGrammar::Native(grammar.into()),
                )
            }));
    }

    pub fn is_native_grammar(&self, name: &str) -> bool {
        matches!(
            self.state.read().grammars.get(&GrammarKey {
                name: name.into(),
                origin: LanguageOrigin::Native,
            }),
            Some(AvailableGrammar::Native(_))
        )
    }

    pub fn is_native_language(&self, name: &LanguageName) -> bool {
        self.state
            .read()
            .available_languages
            .find_by_exact_name(name.as_ref())
            .is_some_and(|language| language.origin == LanguageOrigin::Native)
    }

    /// Adds paths to WASM grammar files, which can be loaded if needed.
    pub fn register_wasm_grammars(
        &self,
        extension_id: Arc<str>,
        grammars: Vec<(Arc<str>, PathBuf)>,
    ) {
        if grammars.is_empty() {
            return;
        }

        let mut state = self.state.write();
        for (name, path) in grammars {
            let previous = state.grammars.insert(
                GrammarKey {
                    name: name.clone(),
                    origin: LanguageOrigin::Extension(extension_id.clone()),
                },
                AvailableGrammar::Unloaded(path),
            );
            if let Some(AvailableGrammar::Loading(_, waiters)) = previous {
                let error = Arc::new(anyhow!(
                    "grammar {name} from extension {extension_id} was re-registered; retry loading the language"
                ));
                for waiter in waiters {
                    if waiter.send(Err(error.clone())).is_err() {
                        log::trace!("grammar {name} load waiter was already dropped");
                    }
                }
            }
        }
        state.version += 1;
        state.reload_count += 1;
        *state.subscription.0.borrow_mut() = ();
    }

    pub fn language_settings(&self) -> AllLanguageSettingsContent {
        self.state.read().language_settings.clone()
    }

    pub fn language_names(&self) -> Vec<LanguageName> {
        let state = self.state.read();
        let mut result = state.available_languages.unloaded_language_names();
        result.extend(
            state
                .languages
                .iter()
                .map(|language| language.config.name.clone()),
        );
        result.sort_unstable_by_key(|language_name| language_name.as_ref().to_lowercase());
        result
    }

    pub fn language_load_error(&self, name: &str) -> Option<Arc<str>> {
        let state = self.state.read();
        let language = state.available_languages.find_by_exact_name(name)?;
        state.language_load_errors.get(&language.id()).cloned()
    }

    pub fn grammar_names(&self) -> Vec<Arc<str>> {
        let state = self.state.read();
        let mut result = state
            .grammars
            .keys()
            .map(|key| key.name.clone())
            .collect::<Vec<_>>();
        result.sort_unstable_by_key(|grammar_name| {
            (grammar_name.to_lowercase(), grammar_name.clone())
        });
        result.dedup();
        result
    }

    /// Add a pre-loaded language to the registry.
    pub fn add(&self, language: Arc<Language>) {
        let mut state = self.state.write();
        state.available_languages.add(AvailableLanguage {
            id: language.id,
            name: language.name(),
            grammar: language.config.grammar.clone(),
            matcher: language.config.matcher.clone(),
            hidden: language.config.hidden,
            manifest_name: None,
            load: Arc::new(|| async { Err(anyhow!("already loaded")) }.boxed()),
            loaded: true,
            origin: LanguageOrigin::Native,
        });
        state.add(language);
    }

    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.state.read().subscription.1.clone()
    }

    /// Returns the number of times that the registry has been changed,
    /// by adding languages or reloading.
    pub fn version(&self) -> usize {
        self.state.read().version
    }

    /// Returns the number of times that the registry has been reloaded.
    pub fn reload_count(&self) -> usize {
        self.state.read().reload_count
    }

    pub fn set_theme(&self, theme: Arc<Theme>) {
        let mut state = self.state.write();
        state.theme = Some(theme.clone());
        for language in &state.languages {
            language.set_theme(theme.syntax());
        }
    }

    pub fn set_language_server_download_dir(&mut self, path: impl Into<Arc<Path>>) {
        self.language_server_download_dir = Some(path.into());
    }

    pub fn language_for_name(
        self: &Arc<Self>,
        name: &str,
    ) -> impl Future<Output = Result<Arc<Language>>> + use<> {
        let language_id = self.state.read().available_languages.find_by_name(name);
        let rx = self.get_or_load_language(language_id);
        async move { rx.await? }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn language_name_for_id(&self, id: LanguageId) -> Option<LanguageName> {
        self.state.read().available_languages.name_for_id(id)
    }

    pub fn language_name_for_extension(self: &Arc<Self>, extension: &str) -> Option<LanguageName> {
        self.state
            .try_read()
            .and_then(|state| state.available_languages.find_name_by_extension(extension))
    }

    pub fn language_for_name_or_extension(
        self: &Arc<Self>,
        string: &str,
    ) -> impl Future<Output = Result<Arc<Language>>> {
        let language_id = self
            .state
            .read()
            .available_languages
            .find_by_name_or_extension(string);
        let rx = self.get_or_load_language(language_id);
        async move { rx.await? }
    }

    pub fn available_language_for_name(self: &Arc<Self>, name: &str) -> Option<AvailableLanguage> {
        let state = self.state.read();
        state.available_languages.find_by_exact_name(name)
    }

    /// Look up a language by its modeline name (vim filetype or emacs mode).
    ///
    /// This performs a case-insensitive match against:
    /// 1. Explicit modeline aliases defined in the language config
    /// 2. The language's grammar name
    /// 3. The language name itself
    pub fn available_language_for_modeline_name(
        self: &Arc<Self>,
        modeline_name: &str,
    ) -> Option<AvailableLanguage> {
        self.state
            .read()
            .available_languages
            .find_by_modeline_name(modeline_name)
    }

    pub fn language_for_file(
        self: &Arc<Self>,
        file: &Arc<dyn File>,
        content: Option<&Rope>,
        cx: &App,
    ) -> Option<LanguageId> {
        let user_file_types = all_language_settings(Some(file), cx);
        let filename = file
            .path()
            .file_name()
            .unwrap_or_else(|| file.file_name(cx));
        let paths = [Some(file.full_path(cx)), file.file_system_abs_path(cx)];
        let path_style = file.path_style(cx);
        let normalized_paths = paths.each_ref().map(|path| {
            if path_style.is_windows()
                && let Some(path) = path.as_deref().and_then(Path::to_str)
                && path.contains('\\')
            {
                Some(PathBuf::from(path.replace('\\', "/")))
            } else {
                None
            }
        });
        let paths = paths
            .iter()
            .filter_map(Option::as_deref)
            .chain(normalized_paths.iter().filter_map(Option::as_deref))
            .collect::<SmallVec<[_; 4]>>();
        self.language_for_file_internal(
            Some(filename),
            &paths,
            content,
            Some(&user_file_types.file_types),
        )
    }

    pub fn language_for_file_path(self: &Arc<Self>, path: &Path) -> Option<LanguageId> {
        self.language_for_file_internal(
            path.file_name().and_then(|filename| filename.to_str()),
            &[path],
            None,
            None,
        )
    }

    #[ztracing::instrument(skip_all)]
    pub fn load_language_for_file_path<'a>(
        self: &Arc<Self>,
        path: &'a Path,
    ) -> impl Future<Output = Result<Arc<Language>>> + 'a {
        let language = self.language_for_file_path(path);

        let this = self.clone();
        async move {
            if let Some(language_id) = language {
                this.load_language(language_id).await?
            } else {
                Err(anyhow!(LanguageNotFound))
            }
        }
    }

    fn language_for_file_internal(
        self: &Arc<Self>,
        filename: Option<&str>,
        paths: &[&Path],
        content: Option<&Rope>,
        user_file_types: Option<&FxHashMap<Arc<str>, (GlobSet, Vec<String>)>>,
    ) -> Option<LanguageId> {
        self.state.read().available_languages.find_for_file(
            filename,
            paths,
            content,
            user_file_types,
        )
    }

    #[ztracing::instrument(skip_all)]
    pub fn load_language(
        self: &Arc<Self>,
        language_id: LanguageId,
    ) -> oneshot::Receiver<Result<Arc<Language>>> {
        let (tx, rx) = oneshot::channel();

        let mut state = self.state.write();

        // If the language is already loaded, resolve with it immediately.
        for loaded_language in state.languages.iter() {
            if loaded_language.id == language_id {
                tx.send(Ok(loaded_language.clone())).unwrap();
                return rx;
            }
        }

        let Some(available_language) = state.available_languages.get_language(language_id) else {
            tx.send(Err(anyhow!(LanguageNotFound))).ok();
            return rx;
        };

        let (language_name, language_load, origin) = (
            available_language.name.clone(),
            available_language.load.clone(),
            available_language.origin.clone(),
        );

        match state.loading_languages.entry(language_id) {
            // If the language is already being loaded, then add this
            // channel to a list that will be sent to when the load completes.
            hash_map::Entry::Occupied(mut entry) => entry.get_mut().push(tx),

            // Otherwise, start loading the language.
            hash_map::Entry::Vacant(entry) => {
                let this = self.clone();

                self.executor
                    .spawn(async move {
                        let language = async {
                            let loaded_language = (language_load)().await?;
                            if let Some(grammar) = loaded_language.config.grammar.clone() {
                                let grammar = Some(this.get_or_load_grammar(grammar, &origin).await?);

                                Language::new_with_id(language_id, loaded_language.config, grammar)
                                    .with_context_provider(loaded_language.context_provider)
                                    .with_toolchain_lister(loaded_language.toolchain_provider)
                                    .with_manifest(loaded_language.manifest_name)
                                    .with_queries_in_background(
                                        loaded_language.queries,
                                        &this.executor,
                                    )
                                    .await
                            } else {
                                Ok(
                                    Language::new_with_id(
                                        language_id,
                                        loaded_language.config,
                                        None,
                                    )
                                    .with_context_provider(loaded_language.context_provider)
                                    .with_manifest(loaded_language.manifest_name)
                                    .with_toolchain_lister(loaded_language.toolchain_provider),
                                )
                            }
                        }
                        .await;

                        let language = language.map(Arc::new);
                        if let Err(error) = &language {
                            log::error!("failed to load language {language_name}:\n{error:?}");
                        }
                        let stale_txs = {
                            let mut state = this.state.write();
                            let is_current = state
                                .available_languages
                                .get_language(language_id)
                                .is_some();
                            if is_current {
                                if let Ok(language) = &language {
                                    state.language_load_errors.remove(&language_id);
                                    state.add(language.clone());
                                    state.mark_language_loaded(language_id);
                                } else if let Err(error) = &language {
                                    let error: Arc<str> = format!("{error:#}").into();
                                    if state.language_load_errors.get(&language_id) != Some(&error) {
                                        state.language_load_errors.insert(language_id, error);
                                        state.version += 1;
                                        *state.subscription.0.borrow_mut() = ();
                                    }
                                }
                                if let Some(txs) = state.loading_languages.remove(&language_id) {
                                    for tx in txs {
                                        let _ = tx.send(match &language {
                                            Ok(language) => Ok(language.clone()),
                                            Err(error) => Err(anyhow!(
                                                "failed to load language {language_name}: {error}"
                                            )),
                                        });
                                    }
                                }
                                None
                            } else {
                                let txs = state
                                    .loading_languages
                                    .remove(&language_id)
                                    .unwrap_or_default();
                                let replacement_id = state
                                    .available_languages
                                    .find_by_exact_name(language_name.0.as_ref())
                                    .map(|language| language.id());
                                Some((txs, replacement_id))
                            }
                        };
                        if let Some((txs, replacement_id)) = stale_txs
                            && !txs.is_empty()
                        {
                            match replacement_id {
                                Some(replacement_id) => {
                                    let result = match this.load_language(replacement_id).await {
                                        Ok(result) => result,
                                        Err(_) => Err(anyhow!(LanguageNotFound)),
                                    };
                                    match result {
                                        Ok(replacement_language) => {
                                            for tx in txs {
                                                let _ = tx.send(Ok(replacement_language.clone()));
                                            }
                                        }
                                        Err(error) => {
                                            let message = format!("{error:#}");
                                            for tx in txs {
                                                let _ = tx.send(Err(anyhow!(
                                                    "failed to load language {language_name}: {message}"
                                                )));
                                            }
                                        }
                                    }
                                }
                                None => {
                                    for tx in txs {
                                        let _ = tx.send(Err(anyhow!(LanguageNotFound)));
                                    }
                                }
                            }
                        }
                    })
                    .detach();

                entry.insert(vec![tx]);
            }
        }

        drop(state);
        rx
    }

    #[ztracing::instrument(skip_all)]
    fn get_or_load_language(
        self: &Arc<Self>,
        language_id: Option<LanguageId>,
    ) -> oneshot::Receiver<Result<Arc<Language>>> {
        let Some(language_id) = language_id else {
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Err(anyhow!(LanguageNotFound)));
            return rx;
        };

        self.load_language(language_id)
    }

    pub fn validate_extension_language_queries(
        self: &Arc<Self>,
        extension_id: Arc<str>,
        config: LanguageConfig,
        queries: LanguageQueries,
    ) -> Task<Result<()>> {
        let this = self.clone();
        self.executor.spawn(async move {
            if let Some(name) = config.grammar.clone() {
                // The replacement may have removed its old grammar declaration.
                let key = this.state.read().grammar_key(
                    name.clone(),
                    &LanguageOrigin::Native,
                    Some(&extension_id),
                )?;
                let grammar = this.get_or_load_grammar(name, &key.origin).await?;
                Language::new(config, Some(grammar)).with_queries(queries)?;
            }
            Ok(())
        })
    }

    fn get_or_load_grammar(
        self: &Arc<Self>,
        name: Arc<str>,
        origin: &LanguageOrigin,
    ) -> impl Future<Output = Result<tree_sitter::Language>> {
        let span = ztracing::debug_span!("get_or_load_grammar", name = &*name.clone());
        let _enter = span.enter();
        let (tx, rx) = oneshot::channel();
        let mut state = self.state.write();

        let key = state.grammar_key(name.clone(), origin, None);
        if let Ok(key) = &key
            && let Some(grammar) = state.grammars.get_mut(key)
        {
            match grammar {
                AvailableGrammar::LoadFailed(error) => {
                    tx.send(Err(error.clone())).ok();
                }
                AvailableGrammar::Native(grammar) | AvailableGrammar::Loaded(_, grammar) => {
                    tx.send(Ok(grammar.clone())).ok();
                }
                AvailableGrammar::Loading(_, txs) => {
                    txs.push(tx);
                }
                AvailableGrammar::Unloaded(wasm_path) => {
                    log::trace!("start loading grammar {name:?}");
                    let this = self.clone();
                    let key = key.clone();
                    let wasm_path = wasm_path.clone();
                    let load_id = Arc::new(());
                    *grammar = AvailableGrammar::Loading(load_id.clone(), vec![tx]);
                    self.executor
                        .spawn(async move {
                            let grammar_result = load_wasm_grammar(&wasm_path).map_err(Arc::new);

                            let value = match &grammar_result {
                                Ok(grammar) => AvailableGrammar::Loaded(wasm_path, grammar.clone()),
                                Err(error) => AvailableGrammar::LoadFailed(error.clone()),
                            };

                            log::trace!("finish loading grammar {name:?}");
                            let mut state = this.state.write();
                            if !matches!(
                                state.grammars.get(&key),
                                Some(AvailableGrammar::Loading(current_load_id, _))
                                    if Arc::ptr_eq(current_load_id, &load_id)
                            ) {
                                return;
                            }
                            let old_value = state.grammars.insert(key, value);
                            if let Some(AvailableGrammar::Loading(_, txs)) = old_value {
                                for tx in txs {
                                    tx.send(grammar_result.clone()).ok();
                                }
                            }
                        })
                        .detach();
                }
            }
        } else {
            tx.send(Err(Arc::new(
                key.err()
                    .unwrap_or_else(|| anyhow!("no such grammar {name}")),
            )))
            .ok();
        }

        async move { rx.await?.map_err(|e| anyhow!(e)) }
    }

    pub fn to_vec(&self) -> Vec<Arc<Language>> {
        self.state.read().languages.to_vec()
    }

    pub fn lsp_adapters(&self, language_name: &LanguageName) -> Vec<Arc<CachedLspAdapter>> {
        self.state
            .read()
            .lsp_adapters
            .get(language_name)
            .cloned()
            .unwrap_or_default()
    }

    pub fn lsp_adapter(
        &self,
        language_name: &LanguageName,
        server_name: &LanguageServerName,
    ) -> Option<Arc<CachedLspAdapter>> {
        self.state
            .read()
            .lsp_adapters
            .get(language_name)?
            .iter()
            .find(|adapter| adapter.name() == *server_name)
            .cloned()
    }

    pub fn all_lsp_adapters(&self) -> Vec<Arc<CachedLspAdapter>> {
        self.state
            .read()
            .all_lsp_adapters
            .values()
            .cloned()
            .collect()
    }

    pub fn adapter_for_name(&self, name: &LanguageServerName) -> Option<Arc<CachedLspAdapter>> {
        self.state.read().all_lsp_adapters.get(name).cloned()
    }

    pub fn update_lsp_binary_status(&self, server_name: LanguageServerName, status: BinaryStatus) {
        self.lsp_binary_status_tx.send(None, server_name, status);
    }

    pub fn update_lsp_binary_status_for_entity(
        &self,
        source: EntityId,
        server_name: LanguageServerName,
        status: BinaryStatus,
    ) {
        self.lsp_binary_status_tx
            .send(Some(source), server_name, status);
    }

    pub fn next_language_server_id(&self) -> LanguageServerId {
        self.state.write().next_language_server_id()
    }

    pub fn language_server_download_dir(&self, name: &LanguageServerName) -> Option<Arc<Path>> {
        self.language_server_download_dir
            .as_ref()
            .map(|dir| Arc::from(dir.join(name.0.as_ref())))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn create_fake_language_server(
        &self,
        server_id: LanguageServerId,
        name: &LanguageServerName,
        binary: lsp::LanguageServerBinary,
        cx: &mut gpui::AsyncApp,
    ) -> Option<lsp::LanguageServer> {
        let mut state = self.state.write();
        let fake_entry = state.fake_server_entries.get_mut(name)?;

        let (server, mut fake_server) = lsp::FakeLanguageServer::new(
            server_id,
            binary,
            name.0.to_string(),
            fake_entry.capabilities.clone(),
            cx,
        );
        fake_entry._server = Some(fake_server.clone());

        if let Some(initializer) = &fake_entry.initializer {
            initializer(&mut fake_server);
        }

        // Emit synchronously so tests can reliably observe server creation even if the LSP startup
        // task hasn't progressed to initialization yet.
        fake_entry.tx.unbounded_send(fake_server).ok();

        Some(server)
    }

    pub fn language_server_binary_statuses(
        &self,
    ) -> (
        mpsc::UnboundedReceiver<(Option<EntityId>, LanguageServerName, BinaryStatus)>,
        Subscription,
    ) {
        self.lsp_binary_status_tx.subscribe()
    }
}

fn load_wasm_grammar(path: &Path) -> Result<tree_sitter::Language> {
    load_wasm_grammar_bytes(path, &std::fs::read(path)?)
}

fn load_wasm_grammar_bytes(path: &Path, bytes: &[u8]) -> Result<tree_sitter::Language> {
    let name = path
        .file_stem()
        .and_then(OsStr::to_str)
        .context("invalid grammar filename")?;
    with_parser(|parser| {
        let mut store = parser.take_wasm_store().context("missing WASM store")?;
        let grammar = store.load_language(name, bytes);
        parser.set_wasm_store(store)?;
        Ok(grammar?)
    })
}

impl LanguageRegistryState {
    fn grammar_key(
        &self,
        name: Arc<str>,
        origin: &LanguageOrigin,
        excluded_extension: Option<&str>,
    ) -> Result<GrammarKey> {
        let own_key = GrammarKey {
            name: name.clone(),
            origin: origin.clone(),
        };
        if self.grammars.contains_key(&own_key)
            && !matches!(origin, LanguageOrigin::Extension(id) if Some(id.as_ref()) == excluded_extension)
        {
            return Ok(own_key);
        }
        let native_key = GrammarKey {
            name: name.clone(),
            origin: LanguageOrigin::Native,
        };
        if self.grammars.contains_key(&native_key) {
            return Ok(native_key);
        }
        let mut candidates = self.grammars.keys().filter(|key| {
            key.name == name
                && matches!(&key.origin, LanguageOrigin::Extension(id) if Some(id.as_ref()) != excluded_extension)
        });
        match (candidates.next(), candidates.next()) {
            (Some(key), None) => Ok(key.clone()),
            (None, _) => Err(anyhow!("no such grammar {name}")),
            (Some(_), Some(_)) => Err(anyhow!(
                "multiple extensions provide grammar {name:?}; the language's extension must declare its own grammar"
            )),
        }
    }

    fn next_language_server_id(&mut self) -> LanguageServerId {
        LanguageServerId(post_inc(&mut self.next_language_server_id))
    }

    fn add(&mut self, language: Arc<Language>) {
        if let Some(theme) = self.theme.as_ref() {
            language.set_theme(theme.syntax());
        }
        self.language_settings.languages.0.insert(
            language.name().0.to_string(),
            LanguageSettingsContent {
                tab_size: language.config.tab_size,
                hard_tabs: language.config.hard_tabs,
                soft_wrap: language.config.soft_wrap.map(crate::to_settings_soft_wrap),
                auto_indent_on_paste: language.config.auto_indent_on_paste,
                ..Default::default()
            },
        );
        self.languages.push(language);
        self.version += 1;
        *self.subscription.0.borrow_mut() = ();
    }

    fn reload(&mut self) {
        self.languages.clear();
        self.language_load_errors.clear();
        self.version += 1;
        self.reload_count += 1;
        self.available_languages.mark_all_unloaded();
        *self.subscription.0.borrow_mut() = ();
    }

    /// Reorders the list of language servers for the given language.
    ///
    /// Uses the provided list of ordered [`CachedLspAdapters`] as the desired order.
    ///
    /// Any existing language servers not present in `ordered_lsp_adapters` will be
    /// appended to the end.
    fn reorder_language_servers(
        &mut self,
        language_name: &LanguageName,
        ordered_lsp_adapters: Vec<Arc<CachedLspAdapter>>,
    ) {
        let Some(lsp_adapters) = self.lsp_adapters.get_mut(language_name) else {
            return;
        };

        let ordered_lsp_adapter_ids = ordered_lsp_adapters
            .iter()
            .map(|lsp_adapter| lsp_adapter.name.clone())
            .collect::<HashSet<_>>();

        let mut new_lsp_adapters = ordered_lsp_adapters;
        for adapter in lsp_adapters.iter() {
            if !ordered_lsp_adapter_ids.contains(&adapter.name) {
                new_lsp_adapters.push(adapter.clone());
            }
        }

        *lsp_adapters = new_lsp_adapters;
    }

    /// Mark the given language as having been loaded, so that the
    /// language registry won't try to load it again.
    fn mark_language_loaded(&mut self, id: LanguageId) {
        self.available_languages.mark_loaded(id);
    }
}

impl ServerStatusSender {
    fn subscribe(&self) -> (mpsc::UnboundedReceiver<ServerStatus>, Subscription) {
        let (tx, rx) = mpsc::unbounded();
        let subscription_id = {
            let mut state = self.state.lock();
            let subscription_id = post_inc(&mut state.next_subscription_id);
            state.txs.insert(subscription_id, tx);
            subscription_id
        };
        let state = self.state.clone();
        let subscription = Subscription::new(move || {
            state.lock().txs.remove(&subscription_id);
        });
        (rx, subscription)
    }

    fn send(&self, source: Option<EntityId>, name: LanguageServerName, status: BinaryStatus) {
        let mut state = self.state.lock();
        state.txs.retain(|_, tx| {
            tx.unbounded_send((source, name.clone(), status.clone()))
                .is_ok()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use util::test::TempTree;

    #[gpui::test]
    async fn user_language_highlights_with_its_own_wasm_grammar(cx: &mut TestAppContext) {
        let tree = TempTree::new(serde_json::json!({
            "records": {
                "config.toml": "name = 'Records'\ngrammar = 'json'\npath_suffixes = ['rec']",
                "highlights.scm": "(number) @number",
            },
            "native": {
                "config.toml": "name = 'Native JSON'\ngrammar = 'json'\npath_suffixes = ['native']",
                "highlights.scm": "(string) @string",
            },
            "malformed": {"config.toml": "name = ["},
            "duplicate": {"config.toml": "name = 'plain text'\npath_suffixes = ['bad']"},
            "missing": {"config.toml": "name = 'Missing'\ngrammar = 'missing'"},
            "invalid": {"config.toml": "name = 'Invalid'\ngrammar = '../records/json'"},
        }));
        std::fs::write(
            tree.path().join("records/json.wasm"),
            include_bytes!("../test_data/json.wasm"),
        )
        .expect("write WASM grammar");
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.register_native_grammars([("json", tree_sitter_json::LANGUAGE)]);
        let fs = fs::FakeFs::new(cx.executor());
        registry.watch_user_languages(fs.clone(), tree.path().to_owned(), true);
        cx.run_until_parked();
        let records = registry
            .load_language_for_file_path(Path::new("test.rec"))
            .await
            .expect("load Records");
        assert_eq!(records.name().as_ref(), "Records");
        assert!(
            records
                .grammar()
                .expect("local grammar")
                .ts_language
                .is_wasm()
        );
        let theme = theme::SyntaxTheme::new([("number".to_owned(), gpui::rgba(0xff0000ff).into())]);
        records.set_theme(&theme);
        let text = Rope::from("[42]");
        let captures = records
            .highlight_text(&text, 0..4)
            .map(|(range, id)| (range, theme.get_capture_name(id)))
            .collect::<Vec<_>>();
        assert_eq!(captures, vec![(1..3, Some("number"))]);
        let native = registry
            .language_for_name("Native JSON")
            .await
            .expect("reuse built-in parser");
        assert!(
            !native
                .grammar()
                .expect("native grammar")
                .ts_language
                .is_wasm()
        );
        assert!(
            registry
                .language_for_file_path(Path::new("test.bad"))
                .is_none()
        );
        assert!(registry.language_for_name("Invalid").await.is_err());
        assert!(registry.language_for_name("Missing").await.is_err());
        let headless = Arc::new(LanguageRegistry::test(cx.executor()));
        headless.watch_user_languages(fs, tree.path().to_owned(), false);
        cx.run_until_parked();
        let language = headless
            .load_language_for_file_path(Path::new("test.rec"))
            .await
            .expect("match without a parser");
        assert_eq!(language.name(), records.name());
        assert!(language.grammar().is_none());
    }

    #[gpui::test]
    async fn user_language_retries_without_a_metadata_change(cx: &mut TestAppContext) {
        let tree = TempTree::new(serde_json::json!({"retry": {"config.toml": "name = 'Retry'"}}));
        let path = tree.path().join("retry/config.toml");
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(tree.path(), tree.path()).await;
        std::fs::write(&path, "name = 'Retry!").expect("write invalid definition");
        let modified = path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .expect("read original modification time");
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.watch_user_languages(fs, tree.path().to_owned(), true);
        cx.run_until_parked();
        assert!(registry.language_for_name("Retry").await.is_err());
        std::fs::write(&path, "name = 'Retry'").expect("repair definition");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(modified))
            .expect("restore modification time");
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(35));
        cx.run_until_parked();
        registry
            .language_for_name("Retry")
            .await
            .expect("load repaired definition on retry");
    }

    #[gpui::test]
    async fn user_language_reloads_wasm_with_unchanged_metadata(cx: &mut TestAppContext) {
        let tree = TempTree::new(serde_json::json!({
            "records": {"config.toml": "name = 'Records'\ngrammar = 'json'"}
        }));
        let folder = tree.path().join("records");
        let wasm = folder.join("json.wasm");
        let mut parser = include_bytes!("../test_data/json.wasm").to_vec();
        // Rename an empty custom section to produce two valid, equal-size modules.
        parser.extend_from_slice(&[0, 2, 1, b'x']);
        std::fs::write(&wasm, &parser).expect("write parser");
        let modified = wasm
            .metadata()
            .and_then(|metadata| metadata.modified())
            .expect("mtime");
        let replace = |bytes: &[u8]| {
            std::fs::write(&wasm, bytes).expect("rewrite parser");
            std::fs::File::options()
                .write(true)
                .open(&wasm)
                .and_then(|file| file.set_modified(modified))
                .expect("restore mtime");
        };
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(tree.path(), tree.path()).await;
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.watch_user_languages(fs, tree.path().to_owned(), true);
        cx.run_until_parked();
        let reconcile = || {
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(35));
            cx.run_until_parked();
        };
        let original = registry
            .language_for_name("Records")
            .await
            .expect("initial parser");
        *parser.last_mut().expect("custom section name") = b'y';
        replace(&parser);
        reconcile();
        let updated = registry
            .language_for_name("Records")
            .await
            .expect("new parser");
        assert_ne!(original.id(), updated.id());
        reconcile();
        assert_eq!(
            registry
                .language_for_name("Records")
                .await
                .expect("unchanged parser")
                .id(),
            updated.id()
        );

        // A config edit must not publish the old parser under a new definition.
        replace(&vec![0; parser.len()]);
        std::fs::write(
            folder.join("config.toml"),
            "name = 'Records'\ngrammar = 'json'\npath_suffixes = ['rec']",
        )
        .expect("edit config");
        reconcile();
        assert_eq!(
            registry
                .language_for_name("Records")
                .await
                .expect("last good parser")
                .id(),
            updated.id()
        );
        replace(&parser);
        reconcile();
        registry
            .load_language_for_file_path(Path::new("test.rec"))
            .await
            .expect("repaired parser with updated config");
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn user_language_reconciles_linked_config_and_parser(cx: &mut TestAppContext) {
        let tree = TempTree::new(serde_json::json!({"records": {}}));
        let folder = tree.path().join("records");
        let config = tree.path().join("definition.toml");
        let wasm = tree.path().join("parser.wasm");
        let parser = include_bytes!("../test_data/json.wasm");
        std::fs::write(&config, "name = 'Records'\ngrammar = 'json'").expect("write config");
        std::fs::write(&wasm, parser).expect("write parser");
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(tree.path(), tree.path()).await;
        std::os::unix::fs::symlink(&config, folder.join("config.toml")).expect("link config");
        std::os::unix::fs::symlink(&wasm, folder.join("json.wasm")).expect("link parser");
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.watch_user_languages(fs, tree.path().to_owned(), true);
        cx.run_until_parked();
        let reconcile = || {
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(35));
            cx.run_until_parked();
        };
        registry
            .language_for_name("Records")
            .await
            .expect("initial definition");
        std::fs::write(&config, "name = 'Entries'\ngrammar = 'json'").expect("edit config");
        reconcile();
        let original = registry
            .language_for_name("Entries")
            .await
            .expect("renamed definition")
            .id();
        std::fs::write(&wasm, "broken").expect("break parser");
        reconcile();
        assert_eq!(
            registry
                .language_for_name("Entries")
                .await
                .expect("last valid parser")
                .id(),
            original
        );
        let mut replacement = parser.to_vec();
        // An empty custom section changes the module without changing its grammar.
        replacement.extend_from_slice(&[0, 2, 1, b'x']);
        std::fs::write(&wasm, replacement).expect("replace parser");
        reconcile();
        assert_ne!(
            registry
                .language_for_name("Entries")
                .await
                .expect("new parser")
                .id(),
            original
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn user_language_reconciles_linked_queries(cx: &mut TestAppContext) {
        let tree = TempTree::new(serde_json::json!({"records": {
            "config.toml": "name = 'Records'\ngrammar = 'json'",
            "queries.scm": "(number) @number",
        }}));
        let folder = tree.path().join("records");
        std::fs::write(
            folder.join("json.wasm"),
            include_bytes!("../test_data/json.wasm"),
        )
        .expect("write JSON parser");
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(tree.path(), tree.path()).await;
        std::os::unix::fs::symlink("queries.scm", folder.join("highlights.scm"))
            .expect("link highlights query");
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.watch_user_languages(fs.clone(), tree.path().to_owned(), true);
        cx.run_until_parked();
        let original = registry
            .language_for_name("Records")
            .await
            .expect("load Records")
            .id();
        let target = folder.join("queries.scm");
        std::fs::write(&target, "(number) @constant").expect("edit linked query");
        fs.emit_fs_event(&target, Some(fs::PathEventKind::Changed));
        cx.run_until_parked();
        let changed = registry
            .language_for_name("Records")
            .await
            .expect("load Records")
            .id();
        assert_ne!(changed, original);
        std::fs::write(&target, "(number) @number")
            .expect("restore linked query without a watch event");
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(35));
        cx.run_until_parked();
        let recovered = registry
            .language_for_name("Records")
            .await
            .expect("load Records")
            .id();
        assert_ne!(recovered, changed);
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(35));
        cx.run_until_parked();
        assert_eq!(
            registry
                .language_for_name("Records")
                .await
                .expect("load Records")
                .id(),
            recovered
        );
    }

    #[gpui::test]
    async fn user_language_reloads_edits_and_recovers_missed_events(cx: &mut TestAppContext) {
        let tree = TempTree::new(serde_json::json!({
            "records": {
                "config.toml": "name = 'Records'\ngrammar = 'json'\npath_suffixes = ['rec']",
                "highlights.scm": "(number) @number",
            },
            "other": { "config.toml": "name = 'Other'\npath_suffixes = ['other']" }
        }));
        let folder = tree.path().join("records");
        let config = folder.join("config.toml");
        let query = folder.join("highlights.scm");
        let wasm = folder.join("json.wasm");
        std::fs::write(&wasm, include_bytes!("../test_data/json.wasm")).expect("write parser");
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(tree.path(), tree.path()).await;
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.watch_user_languages(fs.clone(), tree.path().to_owned(), true);
        cx.run_until_parked();
        let current = || {
            registry
                .language_for_file_path(Path::new("sample.rec"))
                .expect("Records")
        };
        let original = current();
        let other = registry.language_for_name("Other").await.expect("Other");
        let edit = |path: &Path, contents: &str| {
            std::fs::write(path, contents).expect("edit definition");
            fs.emit_fs_event(path, Some(fs::PathEventKind::Changed));
            cx.run_until_parked();
        };
        edit(&query, "(invalid_node) @number");
        assert_eq!(current(), original);
        edit(&query, "(number) @constant");
        let updated = current();
        assert_ne!(updated, original);
        let language = registry
            .language_for_name("Records")
            .await
            .expect("edited Records");
        let theme =
            theme::SyntaxTheme::new([("constant".to_owned(), gpui::rgba(0xff0000ff).into())]);
        language.set_theme(&theme);
        let text = Rope::from("[42]");
        assert_eq!(
            language
                .highlight_text(&text, 0..4)
                .next()
                .map(|(_, id)| theme.get_capture_name(id)),
            Some(Some("constant"))
        );
        edit(&folder.join("README.md"), "unrelated");
        edit(&config, "name = [");
        assert_eq!(current(), updated);
        edit(
            &config,
            "name = 'Records'\ngrammar = 'json'\npath_suffixes = ['rec', 'record']",
        );
        let working = current();
        assert_ne!(working, updated);
        edit(&wasm, "invalid wasm");
        assert_eq!(current(), working);
        std::fs::write(&wasm, include_bytes!("../test_data/json.wasm")).expect("repair parser");
        fs.emit_fs_event(&wasm, Some(fs::PathEventKind::Changed));
        cx.run_until_parked();
        assert_ne!(current(), working);
        assert_eq!(
            registry
                .language_for_name("Other")
                .await
                .expect("other language")
                .id(),
            other.id()
        );

        // No event for this write. Direct reconciliation must still discover it.
        std::fs::write(&config, "name = 'Entries'\npath_suffixes = ['entry']")
            .expect("rename language");
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(35));
        cx.run_until_parked();
        assert!(registry.language_for_name("Records").await.is_err());
        assert!(
            registry
                .language_for_file_path(Path::new("sample.entry"))
                .is_some()
        );

        std::fs::remove_file(&config).expect("remove definition");
        fs.emit_fs_event(&config, Some(fs::PathEventKind::Removed));
        cx.run_until_parked();
        assert!(registry.language_for_name("Entries").await.is_err());
        edit(&config, "name = 'Records'\npath_suffixes = ['rec']");
        assert_ne!(current(), original);
        std::fs::remove_dir_all(&folder).expect("remove folder");
        fs.emit_fs_event(&folder, Some(fs::PathEventKind::Removed));
        cx.run_until_parked();
        assert!(registry.language_for_name("Records").await.is_err());

        std::fs::create_dir(&folder).expect("recreate folder");
        std::fs::write(&config, "name = 'Restored'\npath_suffixes = ['rec']")
            .expect("add definition");
        fs.emit_fs_event(&folder, Some(fs::PathEventKind::Created));
        cx.run_until_parked();
        assert!(registry.language_for_name("Restored").await.is_ok());
    }

    fn grammar_fixtures() -> Result<TempTree> {
        let tree = TempTree::new(serde_json::json!({"html": {}, "html-jinja": {}}));
        std::fs::write(
            tree.path().join("html/html.wasm"),
            include_bytes!("../test_data/grammars/html.wasm"),
        )?;
        std::fs::write(
            tree.path().join("html-jinja/html.wasm"),
            include_bytes!("../test_data/grammars/html-jinja.wasm"),
        )?;
        Ok(tree)
    }

    #[gpui::test]
    async fn staged_language_queries_exclude_removed_own_grammars(cx: &mut TestAppContext) {
        let result: Result<()> = async {
            let tree = grammar_fixtures()?;
            let registry = Arc::new(LanguageRegistry::test(cx.executor()));
            registry.register_wasm_grammars(
                "replacement".into(),
                vec![("html".into(), tree.path().join("html-jinja/html.wasm"))],
            );
            let config = LanguageConfig {
                name: "Replacement".into(),
                grammar: Some("html".into()),
                ..Default::default()
            };
            let queries = || LanguageQueries {
                highlights: Some("(tag_name) @tag".into()),
                ..Default::default()
            };
            assert!(
                registry
                    .validate_extension_language_queries(
                        "replacement".into(),
                        config.clone(),
                        queries(),
                    )
                    .await
                    .is_err()
            );
            registry.register_wasm_grammars(
                "shared".into(),
                vec![("html".into(), tree.path().join("html/html.wasm"))],
            );
            registry
                .validate_extension_language_queries(
                    "replacement".into(),
                    config.clone(),
                    queries(),
                )
                .await?;
            let jinja_queries = LanguageQueries {
                highlights: Some("(jinja) @tag".into()),
                ..Default::default()
            };
            assert!(
                registry
                    .validate_extension_language_queries(
                        "replacement".into(),
                        config.clone(),
                        jinja_queries,
                    )
                    .await
                    .is_err()
            );
            registry.register_wasm_grammars(
                "another".into(),
                vec![("html".into(), tree.path().join("html/html.wasm"))],
            );
            assert!(
                registry
                    .validate_extension_language_queries(
                        "replacement".into(),
                        config.clone(),
                        queries(),
                    )
                    .await
                    .is_err()
            );
            registry.register_native_grammars([("html", tree_sitter_html::LANGUAGE)]);
            registry
                .validate_extension_language_queries("replacement".into(), config, queries())
                .await?;
            Ok(())
        }
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    fn register_html_language(
        registry: &LanguageRegistry,
        extension: &str,
        name: &'static str,
        jinja: bool,
    ) {
        let config = LanguageConfig {
            name: name.into(),
            grammar: Some("html".into()),
            ..Default::default()
        };
        let update = registry.update_extension_languages(
            &[],
            &[],
            vec![LanguageRegistration {
                extension_id: extension.into(),
                name: config.name.clone(),
                grammar_name: config.grammar.clone(),
                matcher: config.matcher.clone(),
                hidden: false,
                load: Arc::new(move || {
                    let config = config.clone();
                    async move {
                        Ok(LoadedLanguage {
                            config,
                            queries: LanguageQueries {
                                injections: jinja.then(|| {
                                    "((jinja) @content (#set! \"language\" \"Jinja-Inline\"))"
                                        .into()
                                }),
                                ..Default::default()
                            },
                            context_provider: None,
                            toolchain_provider: None,
                            manifest_name: None,
                        })
                    }
                    .boxed()
                }),
            }],
        );
        assert!(update.registrations()[0].is_registered());
    }

    #[gpui::test]
    async fn extension_grammars_are_isolated_across_registration_reload_and_removal(
        cx: &mut TestAppContext,
    ) {
        let result: Result<()> = async {
            let tree = grammar_fixtures()?;
            for order in [["html", "html-jinja"], ["html-jinja", "html"]] {
                let registry = Arc::new(LanguageRegistry::test(cx.executor()));
                for extension in order {
                    registry.register_wasm_grammars(
                        extension.into(),
                        vec![("html".into(), tree.path().join(extension).join("html.wasm"))],
                    );
                }
                register_html_language(&registry, "html", "HTML", false);
                register_html_language(&registry, "html-jinja", "HTML-Jinja", true);

                // Reload HTML before Jinja's first load, when no cached language can hide a collision.
                registry.remove_languages(&["HTML".into()], &["html".into()]);
                registry.register_wasm_grammars(
                    "html".into(),
                    vec![("html".into(), tree.path().join("html/html.wasm"))],
                );
                register_html_language(&registry, "html", "HTML", false);
                let jinja = registry.language_for_name("HTML-Jinja").await?;
                let html = registry.language_for_name("HTML").await?;
                assert_ne!(
                    html.grammar().context("HTML grammar")?.ts_language,
                    jinja.grammar().context("Jinja grammar")?.ts_language
                );

                registry.remove_languages(&["HTML".into()], &["html".into()]);
                registry.reload();
                registry.language_for_name("HTML-Jinja").await?;
                assert_eq!(registry.grammar_names(), vec![Arc::<str>::from("html")]);
                registry.remove_languages(&["HTML-Jinja".into()], &["html-jinja".into()]);
                assert!(registry.grammar_names().is_empty());
            }
            Ok(())
        }
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[gpui::test]
    async fn extension_grammar_resolution_preserves_native_and_unambiguous_fallbacks(
        cx: &mut TestAppContext,
    ) {
        let result: Result<()> = async {
            let tree = grammar_fixtures()?;
            let registry = Arc::new(LanguageRegistry::test(cx.executor()));
            registry.register_wasm_grammars(
                "html-jinja".into(),
                vec![("html".into(), tree.path().join("html-jinja/html.wasm"))],
            );
            register_html_language(&registry, "consumer", "Consumer", true);
            registry.language_for_name("Consumer").await?;

            registry.register_wasm_grammars(
                "html".into(),
                vec![("html".into(), tree.path().join("html/html.wasm"))],
            );
            registry.reload();
            let error = registry
                .language_for_name("Consumer")
                .await
                .err()
                .context("ambiguous grammar should fail")?;
            assert!(
                error
                    .to_string()
                    .contains("multiple extensions provide grammar")
            );
            assert!(registry.language_names().contains(&"Consumer".into()));

            registry.register_native_grammars([("html", tree_sitter_html::LANGUAGE)]);
            register_html_language(&registry, "html-jinja", "HTML-Jinja", true);
            registry.register_test_language(LanguageConfig {
                name: "Native HTML".into(),
                grammar: Some("html".into()),
                ..Default::default()
            });
            register_html_language(&registry, "consumer", "Consumer", false);
            let native = registry.language_for_name("Native HTML").await?;
            let consumer = registry.language_for_name("Consumer").await?;
            let jinja = registry.language_for_name("HTML-Jinja").await?;
            assert_eq!(
                native.grammar().context("native grammar")?.ts_language,
                consumer.grammar().context("consumer grammar")?.ts_language
            );
            assert_ne!(
                native.grammar().context("native grammar")?.ts_language,
                jinja.grammar().context("Jinja grammar")?.ts_language
            );
            registry.remove_languages(&["HTML-Jinja".into()], &["html-jinja".into()]);
            assert!(registry.is_native_grammar("html"));
            Ok(())
        }
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[gpui::test]
    async fn failed_language_load_remains_visible_and_can_recover(cx: &mut TestAppContext) {
        let result: Result<()> = async {
            let tree = grammar_fixtures()?;
            let registry = Arc::new(LanguageRegistry::test(cx.executor()));
            registry.register_wasm_grammars(
                "html-jinja".into(),
                vec![("html".into(), tree.path().join("html/html.wasm"))],
            );
            register_html_language(&registry, "html-jinja", "HTML-Jinja", true);
            assert!(registry.language_for_name("HTML-Jinja").await.is_err());
            let error = registry
                .language_load_error("HTML-Jinja")
                .context("load error should be exposed")?;
            assert!(error.contains("jinja"), "{error}");
            assert!(error.contains("injections.scm"), "{error}");
            assert!(registry.language_names().contains(&"HTML-Jinja".into()));
            let version = registry.state.read().version;
            assert!(registry.language_for_name("HTML-Jinja").await.is_err());
            assert_eq!(
                registry.state.read().version,
                version,
                "identical failures must not trigger an endless subscription retry loop"
            );

            registry.register_wasm_grammars(
                "html-jinja".into(),
                vec![("html".into(), tree.path().join("html-jinja/html.wasm"))],
            );
            registry.language_for_name("HTML-Jinja").await?;
            assert!(registry.language_load_error("HTML-Jinja").is_none());
            assert_eq!(
                registry
                    .language_names()
                    .iter()
                    .filter(|name| name.as_ref() == "HTML-Jinja")
                    .count(),
                1
            );
            Ok(())
        }
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[gpui::test(iterations = 10)]
    async fn reregistered_grammar_notifies_waiters_and_loads_replacement(cx: &mut TestAppContext) {
        let result: Result<()> = async {
            let tree = grammar_fixtures()?;
            let registry = Arc::new(LanguageRegistry::test(cx.executor()));
            let origin = LanguageOrigin::Extension("html".into());
            registry.register_wasm_grammars(
                "html".into(),
                vec![("html".into(), tree.path().join("missing/html.wasm"))],
            );
            let first = registry.get_or_load_grammar("html".into(), &origin);
            let second = registry.get_or_load_grammar("html".into(), &origin);
            registry.register_wasm_grammars(
                "html".into(),
                vec![("html".into(), tree.path().join("html/html.wasm"))],
            );
            for waiter in [first, second] {
                let error = waiter
                    .await
                    .expect_err("replaced load must report an error");
                assert!(
                    error.to_string().contains("was re-registered; retry"),
                    "{error}"
                );
            }
            registry.get_or_load_grammar("html".into(), &origin).await?;
            registry.get_or_load_grammar("html".into(), &origin).await?;
            Ok(())
        }
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[gpui::test(iterations = 10)]
    async fn stale_grammar_load_cannot_replace_a_reloaded_provider(cx: &mut TestAppContext) {
        let result: Result<()> = async {
            let tree = grammar_fixtures()?;
            let registry = Arc::new(LanguageRegistry::test(cx.executor()));
            let origin = LanguageOrigin::Extension("html".into());
            registry.register_wasm_grammars(
                "html".into(),
                vec![("html".into(), tree.path().join("missing/html.wasm"))],
            );
            let stale = registry.get_or_load_grammar("html".into(), &origin);
            registry.remove_languages(&[], &["html".into()]);
            registry.register_wasm_grammars(
                "html".into(),
                vec![("html".into(), tree.path().join("html/html.wasm"))],
            );
            let current = registry.get_or_load_grammar("html".into(), &origin);
            assert!(stale.await.is_err());
            current.await?;
            registry.get_or_load_grammar("html".into(), &origin).await?;
            Ok(())
        }
        .await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn dropping_server_status_subscription_unregisters_sender() {
        let sender = ServerStatusSender::default();
        let (_receiver, subscription) = sender.subscribe();
        assert_eq!(sender.state.lock().txs.len(), 1);

        drop(subscription);
        assert!(sender.state.lock().txs.is_empty());
    }

    #[gpui::test]
    fn removing_an_unregistered_grammar_provider_does_not_reload_languages(
        cx: &mut TestAppContext,
    ) {
        let registry = LanguageRegistry::test(cx.executor());
        let version = registry.version();
        let reload_count = registry.reload_count();
        registry.remove_languages(&[], &["theme-only-extension".into()]);
        assert_eq!(registry.version(), version);
        assert_eq!(registry.reload_count(), reload_count);
    }

    fn extension_language_registration(
        name: &'static str,
        path_suffix: &str,
    ) -> LanguageRegistration {
        let config = LanguageConfig {
            name: LanguageName::new_static(name),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec![path_suffix.into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        };
        LanguageRegistration {
            extension_id: "test".into(),
            name: config.name.clone(),
            grammar_name: None,
            matcher: config.matcher.clone(),
            hidden: false,
            load: Arc::new(move || {
                let config = config.clone();
                async move {
                    Ok(LoadedLanguage {
                        config,
                        queries: LanguageQueries::default(),
                        context_provider: None,
                        toolchain_provider: None,
                        manifest_name: None,
                    })
                }
                .boxed()
            }),
        }
    }

    #[gpui::test]
    async fn test_update_extension_languages_replaces_loaded_language(cx: &mut TestAppContext) {
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.update_extension_languages(
            &[],
            &[],
            vec![extension_language_registration("TheLanguage", "old")],
        );
        let old_language = registry.language_for_name("TheLanguage").await.unwrap();

        let update = registry.update_extension_languages(
            &[LanguageName::new_static("TheLanguage")],
            &[],
            vec![extension_language_registration("TheLanguage", "new")],
        );
        assert_eq!(update.removed(), [LanguageName::new_static("TheLanguage")]);
        assert_eq!(
            update.registrations(),
            [LanguageRegistrationStatus::Registered]
        );

        let new_language = registry.language_for_name("TheLanguage").await.unwrap();
        assert!(!Arc::ptr_eq(&old_language, &new_language));
        assert_eq!(
            new_language.config.matcher.path_suffixes,
            vec!["new".to_string()],
            "removing and re-registering a loaded language in one update must evict the old one"
        );
    }

    #[gpui::test]
    async fn test_update_extension_languages_rejects_native_names(cx: &mut TestAppContext) {
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        registry.register_test_language(LanguageConfig {
            name: LanguageName::new_static("TheLanguage"),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["native".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        let version = registry.version();
        let reload_count = registry.reload_count();

        let update = registry.update_extension_languages(
            &[],
            &[],
            vec![extension_language_registration("TheLanguage", "extension")],
        );
        assert!(update.removed().is_empty());
        assert_eq!(
            update.registrations(),
            [LanguageRegistrationStatus::Rejected]
        );
        assert_eq!(registry.version(), version);
        assert_eq!(registry.reload_count(), reload_count);

        let language = registry.language_for_name("TheLanguage").await.unwrap();
        assert_eq!(
            language.config.matcher.path_suffixes,
            vec!["native".to_string()]
        );
    }

    #[gpui::test]
    fn test_update_extension_languages_notifies_once(cx: &mut TestAppContext) {
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        let reload_count = registry.reload_count();

        let update = registry.update_extension_languages(
            &[],
            &[],
            vec![
                extension_language_registration("First", "first"),
                extension_language_registration("Second", "second"),
                extension_language_registration("Third", "third"),
            ],
        );
        assert_eq!(
            update.registrations(),
            [LanguageRegistrationStatus::Registered; 3]
        );
        assert_eq!(registry.reload_count(), reload_count + 1);

        let version = registry.version();
        let update = registry.update_extension_languages(&[], &[], Vec::new());
        assert!(update.removed().is_empty() && update.registrations().is_empty());
        assert_eq!(registry.version(), version);
        assert_eq!(registry.reload_count(), reload_count + 1);
    }
}
