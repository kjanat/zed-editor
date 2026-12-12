mod extension_lsp_adapter;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use extension::{ExtensionGrammarProxy, ExtensionHostProxy, ExtensionLanguageProxy};
use gpui::{App, Entity, Task, WeakEntity};
use language::{
    ExtensionLanguagesUpdateOutcome, LanguageConfig, LanguageName, LanguageQueries,
    LanguageRegistration, LanguageRegistry,
};
use project::LspStore;

#[derive(Clone)]
pub enum LspAccess {
    ViaLspStore(WeakEntity<LspStore>),
    ViaWorkspaces(Arc<dyn Fn(&mut App) -> Result<Vec<Entity<LspStore>>> + Send + Sync + 'static>),
    Noop,
}

pub fn init(
    lsp_access: LspAccess,
    extension_host_proxy: Arc<ExtensionHostProxy>,
    language_registry: Arc<LanguageRegistry>,
) {
    let language_server_registry_proxy = LanguageServerRegistryProxy {
        language_registry,
        lsp_access,
    };
    extension_host_proxy.register_grammar_proxy(language_server_registry_proxy.clone());
    extension_host_proxy.register_language_proxy(language_server_registry_proxy.clone());
    extension_host_proxy.register_language_server_proxy(language_server_registry_proxy);
}

#[derive(Clone)]
struct LanguageServerRegistryProxy {
    language_registry: Arc<LanguageRegistry>,
    lsp_access: LspAccess,
}

impl ExtensionGrammarProxy for LanguageServerRegistryProxy {
    fn validate_language_queries(
        &self,
        extension_id: Arc<str>,
        config: LanguageConfig,
        queries: LanguageQueries,
    ) -> Task<Result<()>> {
        self.language_registry
            .validate_extension_language_queries(extension_id, config, queries)
    }

    fn is_native_grammar(&self, name: &str) -> bool {
        self.language_registry.is_native_grammar(name)
    }

    #[ztracing::instrument(skip_all)]
    fn register_grammars(&self, extension_id: Arc<str>, grammars: Vec<(Arc<str>, PathBuf)>) {
        self.language_registry
            .register_wasm_grammars(extension_id, grammars)
    }
}

impl ExtensionLanguageProxy for LanguageServerRegistryProxy {
    fn is_native_language(&self, language: &LanguageName) -> bool {
        self.language_registry.is_native_language(language)
    }
    #[ztracing::instrument(skip_all)]
    fn update_languages(
        &self,
        languages_to_remove: &[LanguageName],
        extensions_to_remove: &[Arc<str>],
        registrations: Vec<LanguageRegistration>,
    ) -> ExtensionLanguagesUpdateOutcome {
        self.language_registry.update_extension_languages(
            languages_to_remove,
            extensions_to_remove,
            registrations,
        )
    }
}
