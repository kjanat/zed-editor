//! This module defines an LSP Tree.
//!
//! An LSP Tree is responsible for determining which language servers apply to a given project path.
//!
//! ## RPC
//! LSP Tree is transparent to RPC peers; when clients ask host to spawn a new language server, the host will perform LSP Tree lookup for provided path; it may decide
//! to reuse existing language server.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
};

use collections::IndexMap;
use gpui::{App, Entity};
use language::{
    CachedLspAdapter, LanguageName, LanguageRegistry, ManifestDelegate, ManifestName, Toolchain,
    language_settings::AllLanguageSettings,
};
use lsp::LanguageServerName;
use settings::{Settings, SettingsLocation, WorktreeId};
use std::sync::OnceLock;
use util::rel_path::RelPath;

use crate::{
    LanguageServerId, ProjectPath,
    project_settings::{LspSettings, ProjectSettings},
    toolchain_store::LocalToolchainStore,
};

use super::ManifestTree;

#[derive(Clone, Debug, Default)]
pub(crate) struct ServersForWorktree {
    // An empty server selection is still a manifest boundary for this language.
    pub(crate) manifests: BTreeMap<LanguageName, BTreeSet<Arc<RelPath>>>,
    pub(crate) roots: BTreeMap<
        Arc<RelPath>,
        BTreeMap<LanguageServerName, (Arc<InnerTreeNode>, BTreeSet<LanguageName>)>,
    >,
}

pub struct LanguageServerTree {
    manifest_tree: Entity<ManifestTree>,
    pub(crate) instances: BTreeMap<WorktreeId, ServersForWorktree>,
    languages: Arc<LanguageRegistry>,
    toolchains: Entity<LocalToolchainStore>,
}

/// A node in language server tree represents either:
/// - A language server that has already been initialized/updated for a given project
/// - A soon-to-be-initialized language server.
#[derive(Clone, Debug)]
pub struct LanguageServerTreeNode(Weak<InnerTreeNode>);

/// Describes a request to launch a language server.
#[derive(Clone, Debug)]
pub(crate) struct LaunchDisposition {
    pub(crate) adapter: Arc<CachedLspAdapter>,
    /// Path to the root directory of a subproject.
    pub(crate) path: ProjectPath,
    pub(crate) settings: Arc<LspSettings>,
    pub(crate) toolchain: Option<Toolchain>,
}

impl LanguageServerTreeNode {
    /// Returns a language server ID for this node if there is one.
    /// Returns None if this node has not been initialized yet or it is no longer in the tree.
    pub(crate) fn server_id(&self) -> Option<LanguageServerId> {
        self.0.upgrade()?.id.get().copied()
    }

    /// Returns a language server ID for this node if it has already been initialized; otherwise runs the provided closure to initialize the language server node in a tree.
    /// May return None if the node no longer belongs to the server tree it was created in.
    pub(crate) fn server_id_or_init(
        &self,
        init: impl FnOnce(&Arc<LaunchDisposition>) -> LanguageServerId,
    ) -> Option<LanguageServerId> {
        let this = self.0.upgrade()?;
        Some(*this.id.get_or_init(|| init(&this.disposition)))
    }

    /// Returns a language server name as the language server adapter would return.
    pub fn name(&self) -> Option<LanguageServerName> {
        self.0
            .upgrade()
            .map(|node| node.disposition.adapter.name.clone())
    }
}

impl From<Weak<InnerTreeNode>> for LanguageServerTreeNode {
    fn from(weak: Weak<InnerTreeNode>) -> Self {
        LanguageServerTreeNode(weak)
    }
}

#[derive(Debug)]
pub struct InnerTreeNode {
    id: OnceLock<LanguageServerId>,
    disposition: Arc<LaunchDisposition>,
}

impl InnerTreeNode {
    fn new(
        adapter: Arc<CachedLspAdapter>,
        path: ProjectPath,
        settings: LspSettings,
        toolchain: Option<Toolchain>,
    ) -> Self {
        InnerTreeNode {
            id: Default::default(),
            disposition: Arc::new(LaunchDisposition {
                adapter,
                path,
                settings: settings.into(),
                toolchain,
            }),
        }
    }

    fn matches_adapter(&self, adapter: &CachedLspAdapter) -> bool {
        self.disposition.adapter.adapter.is_project_defined()
            == adapter.adapter.is_project_defined()
    }

    pub(crate) fn is_reused_in(&self, worktree_id: WorktreeId) -> bool {
        self.disposition.path.worktree_id != worktree_id
    }

    pub(crate) fn id(&self) -> Option<LanguageServerId> {
        self.id.get().copied()
    }
}

impl LanguageServerTree {
    pub(crate) fn new(
        manifest_tree: Entity<ManifestTree>,
        languages: Arc<LanguageRegistry>,
        toolchains: Entity<LocalToolchainStore>,
    ) -> Self {
        Self {
            manifest_tree,
            instances: Default::default(),
            languages,
            toolchains,
        }
    }

    pub(crate) fn has_superseded_adapter(&self) -> bool {
        self.instances.values().any(|servers| {
            servers.roots.values().any(|nodes| {
                nodes.iter().any(|(name, (node, _))| {
                    node.disposition.adapter.adapter.is_project_defined()
                        && self.languages.adapter_for_name(name).is_some()
                })
            })
        })
    }

    /// Get all initialized language server IDs for a given path.
    pub(crate) fn get<'a>(
        &'a self,
        path: ProjectPath,
        language_name: LanguageName,
        manifest_name: Option<&ManifestName>,
        delegate: &Arc<dyn ManifestDelegate>,
        cx: &mut App,
    ) -> impl Iterator<Item = LanguageServerId> + 'a {
        let manifest_location = self.manifest_location_for_path(&path, manifest_name, delegate, cx);
        let adapters = self.adapters_for_language(&manifest_location, &language_name, cx);
        self.get_with_adapters(manifest_location, adapters)
    }

    /// Get all language server root points for a given path and language; the language servers might already be initialized at a given path.
    pub(crate) fn walk<'a>(
        &'a mut self,
        path: ProjectPath,
        language_name: LanguageName,
        manifest_name: Option<&ManifestName>,
        delegate: &Arc<dyn ManifestDelegate>,
        cx: &'a mut App,
    ) -> impl Iterator<Item = LanguageServerTreeNode> + 'a {
        let manifest_location = self.manifest_location_for_path(&path, manifest_name, delegate, cx);
        let adapters = self.adapters_for_language(&manifest_location, &language_name, cx);
        self.init_with_adapters(manifest_location, language_name, adapters, cx)
    }

    fn init_with_adapters<'a>(
        &'a mut self,
        root_path: ProjectPath,
        language_name: LanguageName,
        adapters: IndexMap<LanguageServerName, (LspSettings, Arc<CachedLspAdapter>)>,
        cx: &'a App,
    ) -> impl Iterator<Item = LanguageServerTreeNode> + 'a {
        self.instances
            .entry(root_path.worktree_id)
            .or_default()
            .manifests
            .entry(language_name.clone())
            .or_default()
            .insert(root_path.path.clone());
        adapters.into_iter().map(move |(_, (settings, adapter))| {
            let root_path = root_path.clone();
            let inner_node = self
                .instances
                .entry(root_path.worktree_id)
                .or_default()
                .roots
                .entry(root_path.path.clone())
                .or_default()
                .entry(adapter.name());
            let new_node = || {
                let toolchain = self.toolchains.read(cx).active_toolchain(
                    root_path.worktree_id,
                    &root_path.path,
                    language_name.clone(),
                );

                (
                    Arc::new(InnerTreeNode::new(
                        adapter.clone(),
                        root_path.clone(),
                        settings.clone(),
                        toolchain,
                    )),
                    BTreeSet::new(),
                )
            };
            let (node, languages) = inner_node.or_insert_with(new_node);
            if !node.matches_adapter(&adapter) {
                *node = new_node().0;
            }
            languages.insert(language_name.clone());
            Arc::downgrade(node).into()
        })
    }

    fn get_with_adapters<'a>(
        &'a self,
        root_path: ProjectPath,
        adapters: IndexMap<LanguageServerName, (LspSettings, Arc<CachedLspAdapter>)>,
    ) -> impl Iterator<Item = LanguageServerId> + 'a {
        adapters.into_iter().filter_map(move |(_, (_, adapter))| {
            let root_path = root_path.clone();
            let inner_node = self
                .instances
                .get(&root_path.worktree_id)?
                .roots
                .get(&root_path.path)?
                .get(&adapter.name())?;
            if !inner_node.0.matches_adapter(&adapter) {
                return None;
            }
            inner_node.0.id.get().copied()
        })
    }

    fn manifest_location_for_path(
        &self,
        path: &ProjectPath,
        manifest_name: Option<&ManifestName>,
        delegate: &Arc<dyn ManifestDelegate>,
        cx: &mut App,
    ) -> ProjectPath {
        // Find out what the root location of our subproject is.
        // That's where we'll look for language settings (that include a set of language servers).
        self.manifest_tree.update(cx, |this, cx| {
            this.root_for_path_or_worktree_root(path, manifest_name, delegate, cx)
        })
    }

    fn adapters_for_language(
        &self,
        manifest_location: &ProjectPath,
        language_name: &LanguageName,
        cx: &App,
    ) -> IndexMap<LanguageServerName, (LspSettings, Arc<CachedLspAdapter>)> {
        let settings_location = SettingsLocation {
            worktree_id: manifest_location.worktree_id,
            path: &manifest_location.path,
        };
        let settings = AllLanguageSettings::get(Some(settings_location), cx).language(
            Some(settings_location),
            Some(language_name),
            cx,
        );
        if !settings.enable_language_server {
            return Default::default();
        }
        let available_lsp_adapters = self.languages.lsp_adapters(language_name);
        let available_language_servers = available_lsp_adapters
            .iter()
            .filter(|lsp_adapter| !lsp_adapter.is_opt_in_for(language_name))
            .map(|lsp_adapter| lsp_adapter.name.clone())
            .collect::<Vec<_>>();

        let desired_language_servers =
            settings.customized_language_servers(&available_language_servers);
        let project_settings = ProjectSettings::get(Some(settings_location), cx);
        let global_env = &project_settings.global_lsp_settings.env;
        let mut registered_adapters = IndexMap::default();
        let adapters_with_settings = desired_language_servers
            .into_iter()
            .filter_map(|desired_adapter| {
                let mut adapter_settings = project_settings
                    .lsp
                    .get(&desired_adapter)
                    .cloned()
                    .unwrap_or_default();
                let registered = available_lsp_adapters
                    .iter()
                    .find(|adapter| adapter.name == desired_adapter)
                    .cloned()
                    .or_else(|| {
                        let adapter = self
                            .languages
                            .load_available_lsp_adapter(&desired_adapter)?;
                        self.languages
                            .register_lsp_adapter(language_name.clone(), adapter.adapter.clone());
                        Some(adapter)
                    });
                let adapter = if let Some(adapter) = registered {
                    registered_adapters.insert(adapter.name(), adapter.clone());
                    adapter
                } else if crate::lsp_store::has_configured_binary(&adapter_settings)
                    && let Some(adapter) = self.languages.adapter_for_name(&desired_adapter)
                {
                    // The same server can already be registered for another language.
                    // This explicit selection must not make it a global default here.
                    adapter
                } else {
                    // A command from one project must never become a default in another.
                    crate::lsp_store::configured_lsp_adapter(
                        desired_adapter,
                        &adapter_settings,
                        manifest_location.path.clone(),
                    )?
                };
                if !global_env.is_empty() {
                    let binary = adapter_settings.binary.get_or_insert_default();
                    let mut env = global_env.clone();
                    env.extend(binary.env.take().unwrap_or_default());
                    binary.env = Some(env);
                }
                Some((adapter.name(), (adapter_settings, adapter)))
            })
            .collect::<IndexMap<_, _>>();
        // After starting all the language servers, reorder them to reflect the desired order
        // based on the settings.
        //
        // This is done, in part, to ensure that language servers loaded at different points
        // (e.g., native vs extension) still end up in the right order at the end, rather than
        // it being based on which language server happened to be loaded in first.
        self.languages
            .reorder_language_servers(language_name, registered_adapters.into_values().collect());

        adapters_with_settings
    }

    /// Server Tree is built up incrementally via queries for distinct paths of the worktree.
    /// Results of these queries have to be invalidated when data used to build the tree changes.
    ///
    /// The environment of a server tree is a set of all user settings.
    /// Rebasing a tree means invalidating it and building up a new one while reusing the old tree where applicable.
    /// We want to reuse the old tree in order to preserve as many of the running language servers as possible.
    /// E.g. if the user disables one of their language servers for Python, we don't want to shut down any language servers unaffected by this settings change.
    ///
    /// Thus, [`ServerTreeRebase`] mimics the interface of a [`ServerTree`], except that it tries to find a matching language server in the old tree before handing out an uninitialized node.
    pub(crate) fn rebase(&mut self) -> ServerTreeRebase {
        ServerTreeRebase::new(self)
    }

    /// Remove nodes with a given ID from the tree.
    pub(crate) fn remove_nodes(&mut self, ids: &BTreeSet<LanguageServerId>) {
        for servers in self.instances.values_mut() {
            for nodes in &mut servers.roots.values_mut() {
                nodes.retain(|_, (node, _)| node.id.get().is_none_or(|id| !ids.contains(id)));
            }
        }
    }

    pub(crate) fn register_reused(
        &mut self,
        worktree_id: WorktreeId,
        language_name: LanguageName,
        reused: LanguageServerTreeNode,
    ) {
        let Some(node) = reused.0.upgrade() else {
            return;
        };

        self.instances
            .entry(worktree_id)
            .or_default()
            .roots
            .entry(RelPath::empty_arc())
            .or_default()
            .entry(node.disposition.adapter.name.clone())
            .or_insert_with(|| (node, BTreeSet::new()))
            .1
            .insert(language_name);
    }
}

pub(crate) struct ServerTreeRebase {
    old_contents: BTreeMap<WorktreeId, ServersForWorktree>,
    new_tree: LanguageServerTree,
    /// All server IDs seen in the old tree.
    all_server_ids: BTreeMap<LanguageServerId, LanguageServerName>,
    /// Server IDs we've preserved for a new iteration of the tree. `all_server_ids - rebased_server_ids` is the
    /// set of server IDs that can be shut down.
    rebased_server_ids: BTreeSet<LanguageServerId>,
    /// Old server IDs whose root now holds a node with a different identity.
    replaced_server_ids: BTreeMap<LanguageServerId, LanguageServerTreeNode>,
}

impl ServerTreeRebase {
    fn new(old_tree: &LanguageServerTree) -> Self {
        let old_contents = old_tree.instances.clone();
        let all_server_ids = old_contents
            .values()
            .flat_map(|nodes| {
                nodes.roots.values().flat_map(|servers| {
                    servers.values().filter_map(|server| {
                        server
                            .0
                            .id
                            .get()
                            .copied()
                            .map(|id| (id, server.0.disposition.adapter.name.clone()))
                    })
                })
            })
            .collect();
        let new_tree = LanguageServerTree::new(
            old_tree.manifest_tree.clone(),
            old_tree.languages.clone(),
            old_tree.toolchains.clone(),
        );
        Self {
            old_contents,
            all_server_ids,
            new_tree,
            rebased_server_ids: BTreeSet::new(),
            replaced_server_ids: BTreeMap::new(),
        }
    }

    pub(crate) fn walk<'a>(
        &'a mut self,
        path: ProjectPath,
        language_name: LanguageName,
        manifest_name: Option<&ManifestName>,
        only_server: Option<LanguageServerName>,
        delegate: Arc<dyn ManifestDelegate>,
        cx: &'a mut App,
    ) -> impl Iterator<Item = LanguageServerTreeNode> + 'a {
        let manifest =
            self.new_tree
                .manifest_location_for_path(&path, manifest_name, &delegate, cx);
        let mut adapters = self
            .new_tree
            .adapters_for_language(&manifest, &language_name, cx);
        if let Some(only_server) = only_server {
            adapters.retain(|name, _| *name == only_server);
        }

        self.new_tree
            .init_with_adapters(manifest, language_name, adapters, cx)
            .filter_map(|node| {
                // Inspect result of the query and initialize it ourselves before
                // handing it off to the caller.
                let live_node = node.0.upgrade()?;

                if live_node.id.get().is_some() {
                    return Some(node);
                }

                let disposition = &live_node.disposition;
                let Some((existing_node, _)) = self
                    .old_contents
                    .get(&disposition.path.worktree_id)
                    .and_then(|worktree_nodes| worktree_nodes.roots.get(&disposition.path.path))
                    .and_then(|roots| roots.get(&disposition.adapter.name))
                else {
                    return Some(node);
                };
                let Some(existing_id) = existing_node.id.get().copied() else {
                    return Some(node);
                };
                // Only compare settings that require server restart.
                // Dynamic settings (settings.settings) can be updated via DidChangeConfiguration
                // without restarting the server.
                if existing_node.matches_adapter(&disposition.adapter)
                    && disposition.toolchain == existing_node.disposition.toolchain
                    && disposition.settings.binary == existing_node.disposition.settings.binary
                    && disposition.settings.initialization_options
                        == existing_node.disposition.settings.initialization_options
                {
                    self.rebased_server_ids.insert(existing_id);
                    live_node.id.set(existing_id).ok();
                } else {
                    self.replaced_server_ids.insert(existing_id, node.clone());
                }

                Some(node)
            })
    }

    /// Returns IDs of servers that are no longer referenced (and can be shut down),
    /// and the server that took over the root of each of them.
    pub(crate) fn finish(
        self,
    ) -> (
        LanguageServerTree,
        BTreeMap<LanguageServerId, LanguageServerName>,
        BTreeMap<LanguageServerId, LanguageServerId>,
    ) {
        let replacements = self
            .replaced_server_ids
            .into_iter()
            .filter(|(id, _)| !self.rebased_server_ids.contains(id))
            .filter_map(|(id, node)| Some((id, node.server_id()?)))
            .collect();
        (
            self.new_tree,
            self.all_server_ids
                .into_iter()
                .filter(|(id, _)| !self.rebased_server_ids.contains(id))
                .collect(),
            replacements,
        )
    }

    pub(crate) fn keeps(&self, id: LanguageServerId) -> bool {
        self.rebased_server_ids.contains(&id)
    }

    pub(crate) fn server_tree(&mut self) -> &mut LanguageServerTree {
        &mut self.new_tree
    }
}
