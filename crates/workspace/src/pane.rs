use crate::{
    CloseWindow, NewCenterTerminal, NewFile, NewTerminal, OpenInTerminal, OpenOptions,
    OpenTerminal, OpenVisible, SplitDirection, ToggleFileFinder, ToggleProjectSymbols, ToggleZoom,
    Workspace, WorkspaceItemBuilder, ZoomIn, ZoomOut,
    focus_follows_mouse::FocusFollowsMouse as _,
    invalid_item_view::InvalidItemView,
    item::{
        ActivateOnClose, ClosePosition, Item, ItemBufferKind, ItemHandle, ItemSettings,
        PreviewTabsSettings, ProjectItemKind, SaveOptions, ShowCloseButton, ShowDiagnostics,
        TabContentParams, TabTooltipContent, WeakItemHandle,
    },
    move_item,
    notifications::NotifyResultExt,
    toolbar::Toolbar,
    workspace_settings::{AutosaveSetting, FocusFollowsMouse, TabBarSettings, WorkspaceSettings},
};
use anyhow::Result;
use collections::{BTreeSet, HashMap, HashSet, VecDeque};
use futures::{StreamExt, stream::FuturesUnordered};
use git::{CopyFilePermalink, OpenFilePermalink};
use gpui::{
    Action, Anchor, AnyElement, App, AsyncWindowContext, ClickEvent, ClipboardItem, Context,
    DragMoveEvent, Entity, EntityId, EventEmitter, ExternalPaths, FocusHandle, FocusOutEvent,
    Focusable, KeyContext, MouseButton, NavigationDirection, Pixels, Point, PromptLevel, Render,
    ScrollHandle, Subscription, Task, TaskExt, WeakEntity, WeakFocusHandle, Window, actions,
    prelude::*,
};
use itertools::Itertools;
use language::{Capability, DiagnosticSeverity};
use parking_lot::Mutex;
use project::{DirectoryLister, Project, ProjectEntryId, ProjectPath, WorktreeId};
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{Settings, SettingsStore};
use std::{
    any::Any,
    cell::OnceCell,
    cmp, fmt, mem,
    num::NonZeroUsize,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use theme_settings::ThemeSettings;
use ui::{
    ContextMenu, ContextMenuEntry, ContextMenuItem, DecoratedIcon, IconButtonShape, IconDecoration,
    IconDecorationKind, Indicator, PopoverMenu, PopoverMenuHandle, Tab, TabBar, TabPosition,
    Tooltip, prelude::*, right_click_menu,
};
use util::{
    ResultExt, debug_panic, markdown::MarkdownInlineCode, maybe, paths::PathStyle,
    serde::default_true, truncate_and_remove_front,
};

/// A selected entry in e.g. project panel.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SelectedEntry {
    pub worktree_id: WorktreeId,
    pub entry_id: ProjectEntryId,
}

/// A group of selected entries from project panel.
#[derive(Debug)]
pub struct DraggedSelection {
    pub active_selection: SelectedEntry,
    pub marked_selections: Arc<[SelectedEntry]>,
}

impl DraggedSelection {
    pub fn items<'a>(&'a self) -> Box<dyn Iterator<Item = &'a SelectedEntry> + 'a> {
        if self.marked_selections.contains(&self.active_selection) {
            Box::new(self.marked_selections.iter())
        } else {
            Box::new(std::iter::once(&self.active_selection))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SaveIntent {
    /// write all files (even if unchanged)
    /// prompt before overwriting on-disk changes
    Save,
    /// same as Save, but always formats regardless of the format_on_save setting
    FormatAndSave,
    /// same as Save, but without auto formatting
    SaveWithoutFormat,
    /// write any files that have local changes
    /// prompt before overwriting on-disk changes
    SaveAll,
    /// always prompt for a new path
    SaveAs,
    /// prompt "you have unsaved changes" before writing
    Close,
    /// write all dirty files, don't prompt on conflict
    Overwrite,
    /// skip all save-related behavior
    Skip,
}

/// Activates a specific item in the pane by its index.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
pub struct ActivateItem(pub usize);

/// Closes the currently active item in the pane.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
pub struct CloseActiveItem {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
    #[serde(default)]
    pub close_pinned: bool,
}

/// Closes all inactive items in the pane.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
#[action(deprecated_aliases = ["pane::CloseInactiveItems"])]
pub struct CloseOtherItems {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
    #[serde(default)]
    pub close_pinned: bool,
}

/// Closes all multibuffers in the pane.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
pub struct CloseMultibufferItems {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
    #[serde(default)]
    pub close_pinned: bool,
}

/// Closes all items in the pane.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
pub struct CloseAllItems {
    #[serde(default)]
    pub save_intent: Option<SaveIntent>,
    #[serde(default)]
    pub close_pinned: bool,
}

/// Closes all items that have no unsaved changes.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
pub struct CloseCleanItems {
    #[serde(default)]
    pub close_pinned: bool,
}

/// Closes all items to the right of the current item.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
pub struct CloseItemsToTheRight {
    #[serde(default)]
    pub close_pinned: bool,
}

/// Closes all items to the left of the current item.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
pub struct CloseItemsToTheLeft {
    #[serde(default)]
    pub close_pinned: bool,
}

/// Reveals the current item in the project panel.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
pub struct RevealInProjectPanel {
    #[serde(skip)]
    pub entry_id: Option<u64>,
}

/// Opens the search interface with the specified configuration.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields)]
pub struct DeploySearch {
    #[serde(default)]
    pub replace_enabled: bool,
    #[serde(default)]
    pub included_files: Option<String>,
    #[serde(default)]
    pub excluded_files: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub regex: Option<bool>,
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    #[serde(default)]
    pub whole_word: Option<bool>,
    #[serde(default)]
    pub include_ignored: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Debug, Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub enum SplitMode {
    /// Clone the current pane.
    #[default]
    ClonePane,
    /// Create an empty new pane.
    EmptyPane,
    /// Move the item into a new pane. This will map to nop if only one pane exists.
    MovePane,
}

macro_rules! split_structs {
    ($($name:ident => $doc:literal),* $(,)?) => {
        $(
            #[doc = $doc]
            #[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Default, Action)]
            #[action(namespace = pane)]
            #[serde(deny_unknown_fields, default)]
            pub struct $name {
                pub mode: SplitMode,
            }
        )*
    };
}

split_structs!(
    SplitLeft => "Splits the pane to the left.",
    SplitRight => "Splits the pane to the right.",
    SplitUp => "Splits the pane upward.",
    SplitDown => "Splits the pane downward.",
    SplitHorizontal => "Splits the pane horizontally.",
    SplitVertical => "Splits the pane vertically."
);

/// Activates the previous item in the pane.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields, default)]
pub struct ActivatePreviousItem {
    /// Whether to wrap from the first item to the last item.
    #[serde(default = "default_true")]
    pub wrap_around: bool,
}

impl Default for ActivatePreviousItem {
    fn default() -> Self {
        Self { wrap_around: true }
    }
}

/// Activates the next item in the pane.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Action)]
#[action(namespace = pane)]
#[serde(deny_unknown_fields, default)]
pub struct ActivateNextItem {
    /// Whether to wrap from the last item to the first item.
    #[serde(default = "default_true")]
    pub wrap_around: bool,
}

impl Default for ActivateNextItem {
    fn default() -> Self {
        Self { wrap_around: true }
    }
}

actions!(
    pane,
    [
        /// Activates the last item in the pane.
        ActivateLastItem,
        /// Switches to the alternate file.
        AlternateFile,
        /// Navigates back in history.
        GoBack,
        /// Navigates forward in history.
        GoForward,
        /// Navigates back in the tag stack.
        GoToOlderTag,
        /// Navigates forward in the tag stack.
        GoToNewerTag,
        /// Joins this pane into the next pane.
        JoinIntoNext,
        /// Joins all panes into one.
        JoinAll,
        /// Reopens the most recently closed item.
        ReopenClosedItem,
        /// Splits the pane to the left, moving the current item.
        SplitAndMoveLeft,
        /// Splits the pane upward, moving the current item.
        SplitAndMoveUp,
        /// Splits the pane to the right, moving the current item.
        SplitAndMoveRight,
        /// Splits the pane downward, moving the current item.
        SplitAndMoveDown,
        /// Swaps the current item with the one to the left.
        SwapItemLeft,
        /// Swaps the current item with the one to the right.
        SwapItemRight,
        /// Toggles preview mode for the current tab.
        TogglePreviewTab,
        /// Toggles pin status for the current tab.
        TogglePinTab,
        /// Unpins all tabs in the pane.
        UnpinAllTabs,
    ]
);

const MAX_NAVIGATION_HISTORY_LEN: usize = 1024;

pub enum Event {
    AddItem {
        item: Box<dyn ItemHandle>,
    },
    ActivateItem {
        local: bool,
        focus_changed: bool,
    },
    Remove {
        focus_on_pane: Option<Entity<Pane>>,
    },
    RemovedItem {
        item: Box<dyn ItemHandle>,
    },
    Split {
        direction: SplitDirection,
        mode: SplitMode,
    },
    ItemPinned,
    ItemUnpinned,
    JoinAll,
    JoinIntoNext,
    ChangeItemTitle,
    Focus,
    ZoomIn,
    ZoomOut,
    UserSavedItem {
        item: Box<dyn WeakItemHandle>,
        save_intent: SaveIntent,
    },
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Event::AddItem { item } => f
                .debug_struct("AddItem")
                .field("item", &item.item_id())
                .finish(),
            Event::ActivateItem { local, .. } => f
                .debug_struct("ActivateItem")
                .field("local", local)
                .finish(),
            Event::Remove { .. } => f.write_str("Remove"),
            Event::RemovedItem { item } => f
                .debug_struct("RemovedItem")
                .field("item", &item.item_id())
                .finish(),
            Event::Split { direction, mode } => f
                .debug_struct("Split")
                .field("direction", direction)
                .field("mode", mode)
                .finish(),
            Event::JoinAll => f.write_str("JoinAll"),
            Event::JoinIntoNext => f.write_str("JoinIntoNext"),
            Event::ChangeItemTitle => f.write_str("ChangeItemTitle"),
            Event::Focus => f.write_str("Focus"),
            Event::ZoomIn => f.write_str("ZoomIn"),
            Event::ZoomOut => f.write_str("ZoomOut"),
            Event::UserSavedItem { item, save_intent } => f
                .debug_struct("UserSavedItem")
                .field("item", &item.id())
                .field("save_intent", save_intent)
                .finish(),
            Event::ItemPinned => f.write_str("ItemPinned"),
            Event::ItemUnpinned => f.write_str("ItemUnpinned"),
        }
    }
}

/// A container for 0 to many items that are open in the workspace.
/// Treats all items uniformly via the [`ItemHandle`] trait, whether it's an editor, search results multibuffer, terminal or something else,
/// responsible for managing item tabs, focus and zoom states and drag and drop features.
/// Can be split, see `PaneGroup` for more details.
pub struct Pane {
    alternate_file_items: (
        Option<Box<dyn WeakItemHandle>>,
        Option<Box<dyn WeakItemHandle>>,
    ),
    focus_handle: FocusHandle,
    items: Vec<Box<dyn ItemHandle>>,
    activation_history: Vec<ActivationHistoryEntry>,
    next_activation_timestamp: Arc<AtomicUsize>,
    zoomed: bool,
    was_focused: bool,
    active_item_index: usize,
    preview_item_id: Option<EntityId>,
    last_focus_handle_by_item: HashMap<EntityId, WeakFocusHandle>,
    item_focus_request: usize,
    item_focus_handles: HashMap<EntityId, WeakFocusHandle>,
    active_item_notifications: Option<(EntityId, Subscription)>,
    nav_history: NavHistory,
    toolbar: Entity<Toolbar>,
    toolbar_update_pending: bool,
    pub(crate) workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    pub drag_split_direction: Option<SplitDirection>,
    can_drop_predicate: Option<Arc<dyn Fn(&dyn Any, &mut Window, &mut App) -> bool>>,
    can_split_predicate:
        Option<Arc<dyn Fn(&mut Self, &dyn Any, &mut Window, &mut Context<Self>) -> bool>>,
    can_toggle_zoom: bool,
    should_display_tab_bar: Rc<dyn Fn(&Window, &mut Context<Pane>) -> bool>,
    should_display_welcome_page: bool,
    render_tab_bar_buttons: Rc<
        dyn Fn(
            &mut Pane,
            &mut Window,
            &mut Context<Pane>,
        ) -> (Option<AnyElement>, Option<AnyElement>),
    >,
    render_tab_bar: Rc<dyn Fn(&mut Pane, &mut Window, &mut Context<Pane>) -> AnyElement>,
    show_tab_bar_buttons: bool,
    max_tabs: Option<NonZeroUsize>,
    use_max_tabs: bool,
    _subscriptions: Vec<Subscription>,
    tab_bar_scroll_handle: ScrollHandle,
    /// This is set to true if a user scroll has occurred more recently than a system scroll
    /// We want to suppress certain system scrolls when the user has intentionally scrolled
    suppress_scroll: bool,
    /// Is None if navigation buttons are permanently turned off (and should not react to setting changes).
    /// Otherwise, when `display_nav_history_buttons` is Some, it determines whether nav buttons should be displayed.
    display_nav_history_buttons: Option<bool>,
    double_click_dispatch_action: Box<dyn Action>,
    save_modals_spawned: HashSet<EntityId>,
    pub new_item_context_menu_handle: PopoverMenuHandle<ContextMenu>,
    pub split_item_context_menu_handle: PopoverMenuHandle<ContextMenu>,
    pinned_tab_count: usize,
    diagnostics: HashMap<ProjectPath, DiagnosticSeverity>,
    zoom_out_on_close: bool,
    focus_follows_mouse: FocusFollowsMouse,
    diagnostic_summary_update: Task<()>,
    /// If a certain project item wants to get recreated with specific data, it can persist its data before the recreation here.
    pub project_item_restoration_data: HashMap<ProjectItemKind, Box<dyn Any + Send>>,
    welcome_page: Option<Entity<crate::welcome::WelcomePage>>,
}

pub struct ActivationHistoryEntry {
    pub entity_id: EntityId,
    pub timestamp: usize,
}

#[derive(Clone)]
pub struct ItemNavHistory {
    history: NavHistory,
    item: Arc<dyn WeakItemHandle>,
}

#[derive(Clone)]
pub struct NavHistory(Arc<Mutex<NavHistoryState>>);

#[derive(Clone)]
struct NavHistoryState {
    mode: NavigationMode,
    backward_stack: VecDeque<NavigationEntry>,
    forward_stack: VecDeque<NavigationEntry>,
    closed_stack: VecDeque<NavigationEntry>,
    tag_stack: VecDeque<TagStackEntry>,
    tag_stack_pos: usize,
    paths_by_item: HashMap<EntityId, (ProjectPath, Option<PathBuf>)>,
    pane: WeakEntity<Pane>,
    next_timestamp: Arc<AtomicUsize>,
    preview_item_id: Option<EntityId>,
}

#[derive(Debug, Default, Copy, Clone)]
pub enum NavigationMode {
    #[default]
    Normal,
    GoingBack,
    GoingForward,
    ClosingItem,
    ReopeningClosedItem,
    Disabled,
}

#[derive(Debug, Default, Copy, Clone)]
pub enum TagNavigationMode {
    #[default]
    Older,
    Newer,
}

#[derive(Clone)]
pub struct NavigationEntry {
    pub item: Arc<dyn WeakItemHandle + Send + Sync>,
    pub data: Option<Arc<dyn Any + Send + Sync>>,
    pub timestamp: usize,
    pub is_preview: bool,
    /// Row position for Neovim-style deduplication. When set, entries with the
    /// same item and row are considered duplicates and deduplicated.
    pub row: Option<u32>,
}

#[derive(Clone)]
pub struct TagStackEntry {
    pub origin: NavigationEntry,
    pub target: NavigationEntry,
}

#[derive(Clone)]
pub struct DraggedTab {
    pub pane: Entity<Pane>,
    pub item: Box<dyn ItemHandle>,
    pub ix: usize,
    pub detail: usize,
    pub is_active: bool,
    pub project_path: Option<ProjectPath>,
}

impl DraggedTab {
    pub fn new(
        pane: Entity<Pane>,
        item: Box<dyn ItemHandle>,
        ix: usize,
        detail: usize,
        is_active: bool,
        cx: &App,
    ) -> Self {
        let project_path = item.project_path(cx);
        Self {
            pane,
            item,
            ix,
            detail,
            is_active,
            project_path,
        }
    }
}

impl EventEmitter<Event> for Pane {}

pub enum Side {
    Left,
    Right,
}

#[derive(Copy, Clone)]
enum PinOperation {
    Pin,
    Unpin,
}

impl Pane {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        next_timestamp: Arc<AtomicUsize>,
        can_drop_predicate: Option<Arc<dyn Fn(&dyn Any, &mut Window, &mut App) -> bool + 'static>>,
        double_click_dispatch_action: Box<dyn Action>,
        use_max_tabs: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let max_tabs = if use_max_tabs {
            WorkspaceSettings::get_global(cx).max_tabs
        } else {
            None
        };

        let subscriptions = vec![
            cx.on_focus(&focus_handle, window, Pane::focus_in),
            cx.on_focus_in(&focus_handle, window, Pane::focus_in),
            cx.on_focus_out(&focus_handle, window, Pane::focus_out),
            cx.observe_global_in::<SettingsStore>(window, Self::settings_changed),
            cx.subscribe(&project, Self::project_events),
        ];

        let handle = cx.entity().downgrade();

        Self {
            alternate_file_items: (None, None),
            focus_handle,
            items: Vec::new(),
            activation_history: Vec::new(),
            next_activation_timestamp: next_timestamp.clone(),
            was_focused: false,
            zoomed: false,
            active_item_index: 0,
            preview_item_id: None,
            max_tabs,
            use_max_tabs,
            last_focus_handle_by_item: Default::default(),
            item_focus_request: 0,
            item_focus_handles: HashMap::default(),
            active_item_notifications: None,
            nav_history: NavHistory(Arc::new(Mutex::new(NavHistoryState {
                mode: NavigationMode::Normal,
                backward_stack: Default::default(),
                forward_stack: Default::default(),
                closed_stack: Default::default(),
                tag_stack: Default::default(),
                tag_stack_pos: Default::default(),
                paths_by_item: Default::default(),
                pane: handle,
                next_timestamp,
                preview_item_id: None,
            }))),
            toolbar: cx.new(|_| Toolbar::new()),
            toolbar_update_pending: false,
            tab_bar_scroll_handle: ScrollHandle::new(),
            suppress_scroll: false,
            drag_split_direction: None,
            workspace,
            project: project.downgrade(),
            can_drop_predicate,
            can_split_predicate: None,
            can_toggle_zoom: true,
            should_display_tab_bar: Rc::new(|_, cx| TabBarSettings::get_global(cx).show),
            should_display_welcome_page: false,
            render_tab_bar_buttons: Rc::new(default_render_tab_bar_buttons),
            render_tab_bar: Rc::new(Self::render_tab_bar),
            show_tab_bar_buttons: TabBarSettings::get_global(cx).show_tab_bar_buttons,
            display_nav_history_buttons: Some(
                TabBarSettings::get_global(cx).show_nav_history_buttons,
            ),
            _subscriptions: subscriptions,
            double_click_dispatch_action,
            save_modals_spawned: HashSet::default(),
            split_item_context_menu_handle: Default::default(),
            new_item_context_menu_handle: Default::default(),
            pinned_tab_count: 0,
            diagnostics: Default::default(),
            zoom_out_on_close: true,
            focus_follows_mouse: WorkspaceSettings::get_global(cx).focus_follows_mouse,
            diagnostic_summary_update: Task::ready(()),
            project_item_restoration_data: HashMap::default(),
            welcome_page: None,
        }
    }

    fn alternate_file(pane: Entity<Pane>, _: &AlternateFile, window: &mut Window, cx: &mut App) {
        let (existing_index, alternative) = {
            let pane = pane.read(cx);
            let Some(alternative) = &pane.alternate_file_items.1 else {
                return;
            };
            (
                pane.index_for_item_id(alternative.id()),
                alternative.upgrade(),
            )
        };
        if let Some(index) = existing_index {
            pane.update(cx, |pane, cx| {
                pane.activate_item(index, true, true, window, cx)
            });
        } else if let Some(alternative) = alternative {
            Self::add_item(&pane, alternative, true, true, None, window, cx);
        }
    }

    pub fn track_alternate_file_items(&mut self) {
        if let Some(item) = self.active_item().map(|item| item.downgrade_item()) {
            let (current, _) = &self.alternate_file_items;
            match current {
                Some(current) => {
                    if current.id() != item.id() {
                        self.alternate_file_items =
                            (Some(item), self.alternate_file_items.0.take());
                    }
                }
                None => {
                    self.alternate_file_items = (Some(item), None);
                }
            }
        }
    }

    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        // We not only check whether our focus handle contains focus, but also
        // whether the active item might have focus, because we might have just activated an item
        // that hasn't rendered yet.
        // Before the next render, we might transfer focus
        // to the item, and `focus_handle.contains_focus` returns false because the `active_item`
        // is not hooked up to us in the dispatch tree.
        self.focus_handle.contains_focused(window, cx)
            || self
                .active_item()
                .and_then(|item| self.item_focus_handles.get(&item.item_id()))
                .and_then(|focus_handle| focus_handle.upgrade())
                .is_some_and(|focus_handle| focus_handle.contains_focused(window, cx))
    }

    fn observe_active_item(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.active_item() else {
            self.active_item_notifications = None;
            return;
        };
        let item_id = item.item_id();
        if self
            .active_item_notifications
            .as_ref()
            .is_some_and(|(observed_item_id, _)| *observed_item_id == item_id)
        {
            return;
        }
        let pane = cx.weak_entity();
        let weak_item = item.downgrade_item();
        let subscription = item.on_notify(
            cx,
            Box::new(move |cx: &mut App| {
                let Some((pane, item)) = pane.upgrade().zip(weak_item.upgrade()) else {
                    return;
                };
                let focus_handle = item.item_focus_handle(cx).downgrade();
                pane.update(cx, |pane, _| {
                    if pane.index_for_item_id(item.item_id()).is_some() {
                        pane.item_focus_handles.insert(item.item_id(), focus_handle);
                    }
                });
            }),
        );
        self.active_item_notifications = Some((item_id, subscription));
    }

    fn focus_item_after_update(
        &mut self,
        item: Box<dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self
            .item_focus_handles
            .get(&item.item_id())
            .and_then(|focus_handle| focus_handle.upgrade())
        {
            Some(focus_handle) => window.focus(&focus_handle, cx),
            None => {
                if !self.focus_handle.contains_focused(window, cx) {
                    window.focus(&self.focus_handle, cx);
                }
            }
        }
        self.item_focus_request += 1;
        let request = self.item_focus_request;
        let focused_before = window.focused(cx);
        let pane = cx.entity();
        window.defer(cx, move |window, cx| {
            if window.focused(cx) != focused_before || pane.read(cx).item_focus_request != request {
                return;
            }
            let focus_handle = item.item_focus_handle(cx);
            window.focus(&focus_handle, cx);
            pane.update(cx, |pane, _| {
                if pane.index_for_item_id(item.item_id()).is_some() {
                    pane.item_focus_handles
                        .insert(item.item_id(), focus_handle.downgrade());
                }
            });
        });
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.was_focused {
            self.was_focused = true;
            self.update_history(self.active_item_index);
            if !self.suppress_scroll && self.items.get(self.active_item_index).is_some() {
                self.update_active_tab(self.active_item_index);
            }
            cx.emit(Event::Focus);
            cx.notify();
        }

        self.update_toolbar_focus(true, window, cx);

        if let Some(active_item) = self.active_item() {
            if self.focus_handle.is_focused(window) {
                // Schedule a redraw next frame, so that the focus changes below take effect
                cx.on_next_frame(window, |_, _, cx| {
                    cx.notify();
                });

                // Pane was focused directly. We need to either focus a view inside the active item,
                // or focus the active item itself
                if let Some(weak_last_focus_handle) =
                    self.last_focus_handle_by_item.get(&active_item.item_id())
                    && let Some(focus_handle) = weak_last_focus_handle.upgrade()
                {
                    focus_handle.focus(window, cx);
                    return;
                }

                self.focus_item_after_update(active_item, window, cx);
            } else if let Some(focused) = window.focused(cx)
                && !self.context_menu_focused(window, cx)
            {
                self.last_focus_handle_by_item
                    .insert(active_item.item_id(), focused.downgrade());
            }
        } else if self.should_display_welcome_page
            && let Some(welcome_page) = self.welcome_page.as_ref()
        {
            if self.focus_handle.is_focused(window) {
                welcome_page.read(cx).focus_handle(cx).focus(window, cx);
            }
        }
    }

    pub fn context_menu_focused(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.new_item_context_menu_handle.is_focused(window, cx)
            || self.split_item_context_menu_handle.is_focused(window, cx)
    }

    fn focus_out(&mut self, _event: FocusOutEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.was_focused = false;
        self.update_toolbar_focus(false, window, cx);

        cx.notify();
    }

    fn update_toolbar_focus(&self, focused: bool, window: &mut Window, cx: &mut Context<Self>) {
        let toolbar = self.toolbar.clone();
        window.defer(cx, move |window, cx| {
            Toolbar::focus_changed(&toolbar, focused, window, cx);
        });
    }

    fn project_events(
        &mut self,
        _project: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        match event {
            project::Event::DiskBasedDiagnosticsFinished { .. }
            | project::Event::DiagnosticsUpdated { .. } => {
                if ItemSettings::get_global(cx).show_diagnostics != ShowDiagnostics::Off {
                    self.diagnostic_summary_update = cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(30))
                            .await;
                        this.update(cx, |this, cx| {
                            this.update_diagnostics(cx);
                            cx.notify();
                        })
                        .log_err();
                    });
                }
            }
            _ => {}
        }
    }

    fn update_diagnostics(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let show_diagnostics = ItemSettings::get_global(cx).show_diagnostics;
        self.diagnostics = if show_diagnostics != ShowDiagnostics::Off {
            project
                .read(cx)
                .diagnostic_summaries(false, cx)
                .filter_map(|(project_path, _, diagnostic_summary)| {
                    if diagnostic_summary.error_count > 0 {
                        Some((project_path, DiagnosticSeverity::ERROR))
                    } else if diagnostic_summary.warning_count > 0
                        && show_diagnostics != ShowDiagnostics::Errors
                    {
                        Some((project_path, DiagnosticSeverity::WARNING))
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            HashMap::default()
        }
    }

    fn settings_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab_bar_settings = TabBarSettings::get_global(cx);

        if let Some(display_nav_history_buttons) = self.display_nav_history_buttons.as_mut() {
            *display_nav_history_buttons = tab_bar_settings.show_nav_history_buttons;
        }

        self.show_tab_bar_buttons = tab_bar_settings.show_tab_bar_buttons;

        if !PreviewTabsSettings::get_global(cx).enabled {
            self.preview_item_id = None;
            self.nav_history.0.lock().preview_item_id = None;
        }

        let workspace_settings = WorkspaceSettings::get_global(cx);

        self.focus_follows_mouse = workspace_settings.focus_follows_mouse;

        let new_max_tabs = workspace_settings.max_tabs;

        if self.use_max_tabs && new_max_tabs != self.max_tabs {
            self.max_tabs = new_max_tabs;
            let pane = cx.entity();
            window.defer(cx, move |window, cx| {
                Self::close_items_on_settings_change(&pane, window, cx);
            });
        }

        self.update_diagnostics(cx);
        cx.notify();
    }

    pub fn active_item_index(&self) -> usize {
        self.active_item_index
    }

    pub fn is_active_item_pinned(&self) -> bool {
        self.is_tab_pinned(self.active_item_index)
    }

    pub fn activation_history(&self) -> &[ActivationHistoryEntry] {
        &self.activation_history
    }

    pub fn set_should_display_tab_bar<F>(&mut self, should_display_tab_bar: F)
    where
        F: 'static + Fn(&Window, &mut Context<Pane>) -> bool,
    {
        self.should_display_tab_bar = Rc::new(should_display_tab_bar);
    }

    pub fn set_should_display_welcome_page(&mut self, should_display_welcome_page: bool) {
        self.should_display_welcome_page = should_display_welcome_page;
    }

    pub fn set_can_split(
        &mut self,
        can_split_predicate: Option<
            Arc<dyn Fn(&mut Self, &dyn Any, &mut Window, &mut Context<Self>) -> bool + 'static>,
        >,
    ) {
        self.can_split_predicate = can_split_predicate;
    }

    pub fn set_can_toggle_zoom(&mut self, can_toggle_zoom: bool, cx: &mut Context<Self>) {
        self.can_toggle_zoom = can_toggle_zoom;
        cx.notify();
    }

    pub fn set_render_tab_bar<F>(&mut self, cx: &mut Context<Self>, render: F)
    where
        F: 'static + Fn(&mut Pane, &mut Window, &mut Context<Pane>) -> AnyElement,
    {
        self.render_tab_bar = Rc::new(render);
        cx.notify();
    }

    pub fn set_render_tab_bar_buttons<F>(&mut self, cx: &mut Context<Self>, render: F)
    where
        F: 'static
            + Fn(
                &mut Pane,
                &mut Window,
                &mut Context<Pane>,
            ) -> (Option<AnyElement>, Option<AnyElement>),
    {
        self.render_tab_bar_buttons = Rc::new(render);
        cx.notify();
    }

    pub fn nav_history_for_item<T: Item>(&self, item: &Entity<T>) -> ItemNavHistory {
        ItemNavHistory {
            history: self.nav_history.clone(),
            item: Arc::new(item.downgrade()),
        }
    }

    pub fn nav_history(&self) -> &NavHistory {
        &self.nav_history
    }

    pub fn nav_history_mut(&mut self) -> &mut NavHistory {
        &mut self.nav_history
    }

    pub fn fork_nav_history(&self) -> NavHistory {
        let history = self.nav_history.0.lock().clone();
        NavHistory(Arc::new(Mutex::new(history)))
    }

    pub fn set_nav_history(&mut self, history: NavHistory, cx: &Context<Self>) {
        self.nav_history = history;
        self.nav_history().0.lock().pane = cx.entity().downgrade();
    }

    pub fn disable_history(&mut self) {
        self.nav_history.disable();
    }

    pub fn enable_history(&mut self) {
        self.nav_history.enable();
    }

    pub fn can_navigate_backward(&self) -> bool {
        !self.nav_history.0.lock().backward_stack.is_empty()
    }

    pub fn can_navigate_forward(&self) -> bool {
        !self.nav_history.0.lock().forward_stack.is_empty()
    }

    pub fn navigate_backward(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            let pane = cx.entity().downgrade();
            window.defer(cx, move |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.go_back(pane, window, cx).detach_and_log_err(cx)
                })
            })
        }
    }

    fn navigate_forward(&mut self, _: &GoForward, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            let pane = cx.entity().downgrade();
            window.defer(cx, move |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace
                        .go_forward(pane, window, cx)
                        .detach_and_log_err(cx)
                })
            })
        }
    }

    pub fn go_to_older_tag(
        &mut self,
        _: &GoToOlderTag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade() {
            let pane = cx.entity().downgrade();
            window.defer(cx, move |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace
                        .navigate_tag_history(pane, TagNavigationMode::Older, window, cx)
                        .detach_and_log_err(cx)
                })
            })
        }
    }

    pub fn go_to_newer_tag(
        &mut self,
        _: &GoToNewerTag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade() {
            let pane = cx.entity().downgrade();
            window.defer(cx, move |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace
                        .navigate_tag_history(pane, TagNavigationMode::Newer, window, cx)
                        .detach_and_log_err(cx)
                })
            })
        }
    }

    fn history_updated(&mut self, cx: &mut Context<Self>) {
        self.toolbar.update(cx, |_, cx| cx.notify());
    }

    pub fn preview_item_id(&self) -> Option<EntityId> {
        self.preview_item_id
    }

    pub fn preview_item(&self) -> Option<Box<dyn ItemHandle>> {
        self.preview_item_id
            .and_then(|id| self.items.iter().find(|item| item.item_id() == id))
            .cloned()
    }

    pub fn preview_item_idx(&self) -> Option<usize> {
        if let Some(preview_item_id) = self.preview_item_id {
            self.items
                .iter()
                .position(|item| item.item_id() == preview_item_id)
        } else {
            None
        }
    }

    pub fn is_active_preview_item(&self, item_id: EntityId) -> bool {
        self.preview_item_id == Some(item_id)
    }

    /// Promotes the item with the given ID to not be a preview item.
    /// This does nothing if it wasn't already a preview item.
    pub fn unpreview_item_if_preview(&mut self, item_id: EntityId) {
        if self.is_active_preview_item(item_id) {
            self.preview_item_id = None;
            self.nav_history.0.lock().preview_item_id = None;
        }
    }

    /// Marks the item with the given ID as the preview item.
    /// This will be ignored if the global setting `preview_tabs` is disabled.
    ///
    /// The old preview item (if there was one) is closed and its index is returned.
    pub fn replace_preview_item_id(
        &mut self,
        item_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let idx = self.close_current_preview_item(window, cx);
        self.set_preview_item_id(Some(item_id), cx);
        idx
    }

    /// Marks the item with the given ID as the preview item.
    /// This will be ignored if the global setting `preview_tabs` is disabled.
    ///
    /// This is a low-level method. Prefer `unpreview_item_if_preview()` or `set_new_preview_item()`.
    pub(crate) fn set_preview_item_id(&mut self, item_id: Option<EntityId>, cx: &App) {
        if item_id.is_none() || PreviewTabsSettings::get_global(cx).enabled {
            self.preview_item_id = item_id;
            self.nav_history.0.lock().preview_item_id = item_id;
        }
    }

    /// Should only be used when deserializing a pane.
    pub fn set_pinned_count(&mut self, count: usize) {
        self.pinned_tab_count = count;
    }

    pub fn pinned_count(&self) -> usize {
        self.pinned_tab_count
    }

    pub fn handle_item_edit(pane: &Entity<Pane>, item_id: EntityId, cx: &mut App) {
        if let Some(preview_item) = pane.read(cx).preview_item()
            && preview_item.item_id() == item_id
            && !preview_item.preserve_preview(cx)
        {
            pane.update(cx, |pane, _| pane.unpreview_item_if_preview(item_id));
        }
    }

    pub(crate) fn open_item(
        pane: &Entity<Pane>,
        project_entry_id: Option<ProjectEntryId>,
        project_path: ProjectPath,
        focus_item: bool,
        allow_preview: bool,
        activate: bool,
        suggested_position: Option<usize>,
        window: &mut Window,
        cx: &mut App,
        build_item: WorkspaceItemBuilder,
    ) -> Box<dyn ItemHandle> {
        let items = pane.read(cx).items.clone();
        let existing_item = items.into_iter().enumerate().find(|(_, item)| {
            item.buffer_kind(cx) == ItemBufferKind::Singleton
                && match project_entry_id {
                    Some(project_entry_id) => {
                        item.project_entry_ids(cx).as_slice() == [project_entry_id]
                    }
                    None => item.project_path(cx).as_ref() == Some(&project_path),
                }
        });

        let set_up_existing_item =
            |index: usize, pane: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                if !allow_preview && let Some(item) = pane.items.get(index) {
                    pane.unpreview_item_if_preview(item.item_id());
                }
                if activate {
                    pane.activate_item(index, focus_item, focus_item, window, cx);
                }
            };

        if let Some((index, existing_item)) = existing_item {
            pane.update(cx, |pane, cx| set_up_existing_item(index, pane, window, cx));
            return existing_item;
        }

        let (preview_was_active, destination_index, new_item) = pane.update(cx, |pane, cx| {
            let preview_was_active = pane.preview_item_idx() == Some(pane.active_item_index);
            // If the item is being opened as preview and we have an existing preview tab,
            // open the new item in the position of the existing preview tab.
            let destination_index = if allow_preview {
                pane.close_current_preview_item(window, cx)
            } else {
                suggested_position
            };
            let new_item = build_item(pane, window, cx);
            (preview_was_active, destination_index, new_item)
        });

        let set_up_new_item = |new_item: Box<dyn ItemHandle>,
                               destination_index: Option<usize>,
                               window: &mut Window,
                               cx: &mut App| {
            let new_item_id = new_item.item_id();

            if allow_preview && preview_was_active {
                pane.update(cx, |pane, cx| {
                    pane.set_preview_item_id(Some(new_item_id), cx)
                });
            }

            if let Some(text) = new_item.telemetry_event_text(cx) {
                telemetry::event!(text);
            }

            Self::add_item_inner(
                pane,
                new_item,
                true,
                focus_item,
                activate,
                destination_index,
                window,
                cx,
            );

            if allow_preview && !preview_was_active {
                pane.update(cx, |pane, cx| {
                    pane.set_preview_item_id(Some(new_item_id), cx)
                });
            }
        };

        // A special case that won't ever get a `project_entry_id` but has to be deduplicated nonetheless.
        if let Some(invalid_buffer_view) = new_item.downcast::<InvalidItemView>() {
            let mut already_open_view = None;
            let mut views_to_close = HashSet::default();
            for existing_error_view in pane
                .read(cx)
                .items_of_type::<InvalidItemView>()
                .filter(|item| item.read(cx).abs_path == invalid_buffer_view.read(cx).abs_path)
            {
                if already_open_view.is_none()
                    && existing_error_view.read(cx).error == invalid_buffer_view.read(cx).error
                    && existing_error_view.read(cx).active_project_path(cx)
                        == invalid_buffer_view.read(cx).active_project_path(cx)
                {
                    already_open_view = Some(existing_error_view);
                } else {
                    views_to_close.insert(existing_error_view.item_id());
                }
            }

            let resulting_item = match already_open_view {
                Some(already_open_view) => {
                    pane.update(cx, |pane, cx| {
                        if let Some(index) = pane.index_for_item_id(already_open_view.item_id()) {
                            set_up_existing_item(index, pane, window, cx);
                        }
                    });
                    Box::new(already_open_view) as Box<_>
                }
                None => {
                    set_up_new_item(new_item.clone(), destination_index, window, cx);
                    new_item
                }
            };

            pane.update(cx, |pane, cx| {
                pane.close_items(window, cx, SaveIntent::Skip, &|existing_item| {
                    views_to_close.contains(&existing_item)
                })
            })
            .detach();

            resulting_item
        } else {
            set_up_new_item(new_item.clone(), destination_index, window, cx);
            new_item
        }
    }

    pub fn close_current_preview_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let item_idx = self.preview_item_idx()?;
        let id = self.preview_item_id()?;
        self.preview_item_id = None;

        let prev_active_item_index = self.active_item_index;
        self.remove_item(id, false, false, window, cx);
        self.active_item_index = prev_active_item_index;
        if item_idx < prev_active_item_index {
            self.active_item_index -= 1;
        }
        self.observe_active_item(cx);
        self.nav_history.0.lock().preview_item_id = None;

        if item_idx < self.items.len() {
            Some(item_idx)
        } else {
            None
        }
    }

    pub fn add_item_inner(
        pane: &Entity<Pane>,
        item: Box<dyn ItemHandle>,
        activate_pane: bool,
        focus_item: bool,
        activate: bool,
        destination_index: Option<usize>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let item_already_exists = pane.read(cx).index_for_item_id(item.item_id()).is_some();
        if !item_already_exists {
            Self::close_items_on_item_open(pane, window, cx);
        }

        let project_entry_id = Self::singleton_entry_id(item.as_ref(), cx);
        let focus_handle = item.item_focus_handle(cx);
        let existing_items = pane.read(cx).items.clone();
        let existing_entry_ids = existing_items
            .iter()
            .map(|existing_item| {
                (
                    existing_item.item_id(),
                    Self::singleton_entry_id(existing_item.as_ref(), cx),
                )
            })
            .collect::<HashMap<_, _>>();

        pane.update(cx, |pane, cx| {
            pane.insert_item(
                item,
                project_entry_id,
                focus_handle,
                &existing_entry_ids,
                activate_pane,
                focus_item,
                activate,
                destination_index,
                window,
                cx,
            )
        });
    }

    fn singleton_entry_id(item: &dyn ItemHandle, cx: &App) -> Option<ProjectEntryId> {
        if item.buffer_kind(cx) == ItemBufferKind::Singleton {
            item.project_entry_ids(cx).first().copied()
        } else {
            None
        }
    }

    fn insert_item(
        &mut self,
        item: Box<dyn ItemHandle>,
        project_entry_id: Option<ProjectEntryId>,
        focus_handle: FocusHandle,
        existing_entry_ids: &HashMap<EntityId, Option<ProjectEntryId>>,
        activate_pane: bool,
        focus_item: bool,
        activate: bool,
        destination_index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(entry_id) = project_entry_id {
            let Some(project) = self.project.upgrade() else {
                return;
            };

            let project = project.read(cx);
            if let Some(project_path) = project.path_for_entry(entry_id, cx) {
                let abs_path = project.absolute_path(&project_path, cx);
                self.nav_history
                    .0
                    .lock()
                    .paths_by_item
                    .insert(item.item_id(), (project_path, abs_path));
            }
        }
        // If no destination index is specified, add or move the item after the
        // active item (or at the start of tab bar, if the active item is pinned)
        let mut insertion_index = {
            cmp::min(
                if let Some(destination_index) = destination_index {
                    destination_index
                } else {
                    cmp::max(self.active_item_index + 1, self.pinned_count())
                },
                self.items.len(),
            )
        };

        // Does the item already exist?
        let existing_item_index = self.items.iter().position(|existing_item| {
            existing_item.item_id() == item.item_id()
                || project_entry_id.is_some_and(|project_entry_id| {
                    existing_entry_ids.get(&existing_item.item_id())
                        == Some(&Some(project_entry_id))
                })
        });
        if let Some(existing_item_index) = existing_item_index {
            // If the item already exists, move it to the desired destination and activate it

            if existing_item_index != insertion_index {
                let existing_item_is_active = existing_item_index == self.active_item_index;

                // If the caller didn't specify a destination and the added item is already
                // the active one, don't move it
                if existing_item_is_active && destination_index.is_none() {
                    insertion_index = existing_item_index;
                } else {
                    let replaced_item = self.items.remove(existing_item_index);
                    self.item_focus_handles.remove(&replaced_item.item_id());
                    if existing_item_index < self.active_item_index {
                        self.active_item_index -= 1;
                    }
                    insertion_index = insertion_index.min(self.items.len());

                    self.items.insert(insertion_index, item.clone());

                    if existing_item_is_active {
                        self.active_item_index = insertion_index;
                    } else if insertion_index <= self.active_item_index {
                        self.active_item_index += 1;
                    }
                }

                cx.notify();
            }
        } else {
            self.items.insert(insertion_index, item.clone());
            cx.notify();

            if activate
                && insertion_index <= self.active_item_index
                && self.preview_item_idx() != Some(self.active_item_index)
            {
                self.active_item_index += 1;
            }
        }

        if self.index_for_item_id(item.item_id()).is_some() {
            self.item_focus_handles
                .insert(item.item_id(), focus_handle.downgrade());
        }
        if activate {
            self.activate_item(insertion_index, activate_pane, focus_item, window, cx);
        }
        self.observe_active_item(cx);
        // Reordering a tab must not trigger first-open behavior.
        if !existing_entry_ids.contains_key(&item.item_id())
            && self.index_for_item_id(item.item_id()).is_some()
        {
            cx.emit(Event::AddItem { item });
        }
    }

    pub fn add_item(
        pane: &Entity<Pane>,
        item: Box<dyn ItemHandle>,
        activate_pane: bool,
        focus_item: bool,
        destination_index: Option<usize>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(text) = item.telemetry_event_text(cx) {
            telemetry::event!(text);
        }

        Self::add_item_inner(
            pane,
            item,
            activate_pane,
            focus_item,
            true,
            destination_index,
            window,
            cx,
        )
    }

    pub fn items_len(&self) -> usize {
        self.items.len()
    }

    pub fn items(&self) -> impl DoubleEndedIterator<Item = &Box<dyn ItemHandle>> {
        self.items.iter()
    }

    pub fn items_of_type<T: Render>(&self) -> impl '_ + Iterator<Item = Entity<T>> {
        self.items
            .iter()
            .filter_map(|item| item.to_any_view().downcast().ok())
    }

    pub fn active_item(&self) -> Option<Box<dyn ItemHandle>> {
        self.items.get(self.active_item_index).cloned()
    }

    fn active_item_id(&self) -> EntityId {
        self.items[self.active_item_index].item_id()
    }

    pub fn pixel_position_of_cursor(&self, cx: &App) -> Option<Point<Pixels>> {
        self.items
            .get(self.active_item_index)?
            .pixel_position_of_cursor(cx)
    }

    pub fn item_for_entry(
        &self,
        entry_id: ProjectEntryId,
        cx: &App,
    ) -> Option<Box<dyn ItemHandle>> {
        self.items.iter().find_map(|item| {
            if item.buffer_kind(cx) == ItemBufferKind::Singleton
                && (item.project_entry_ids(cx).as_slice() == [entry_id])
            {
                Some(item.boxed_clone())
            } else {
                None
            }
        })
    }

    pub fn item_for_path(
        &self,
        project_path: ProjectPath,
        cx: &App,
    ) -> Option<Box<dyn ItemHandle>> {
        self.items.iter().find_map(move |item| {
            if item.buffer_kind(cx) == ItemBufferKind::Singleton
                && (item.project_path(cx).as_slice() == [project_path.clone()])
            {
                Some(item.boxed_clone())
            } else {
                None
            }
        })
    }

    pub fn index_for_item(&self, item: &dyn ItemHandle) -> Option<usize> {
        self.index_for_item_id(item.item_id())
    }

    fn index_for_item_id(&self, item_id: EntityId) -> Option<usize> {
        self.items.iter().position(|i| i.item_id() == item_id)
    }

    pub fn item_for_index(&self, ix: usize) -> Option<&dyn ItemHandle> {
        self.items.get(ix).map(|i| i.as_ref())
    }

    pub fn toggle_zoom(&mut self, _: &ToggleZoom, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_toggle_zoom {
            cx.propagate();
        } else if self.zoomed {
            cx.emit(Event::ZoomOut);
        } else if !self.items.is_empty() {
            if !self.focus_handle.contains_focused(window, cx) {
                cx.focus_self(window);
            }
            cx.emit(Event::ZoomIn);
        }
    }

    pub fn zoom_in(&mut self, _: &ZoomIn, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_toggle_zoom {
            cx.propagate();
        } else if !self.zoomed && !self.items.is_empty() {
            if !self.focus_handle.contains_focused(window, cx) {
                cx.focus_self(window);
            }
            cx.emit(Event::ZoomIn);
        }
    }

    pub fn zoom_out(&mut self, _: &ZoomOut, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_toggle_zoom {
            cx.propagate();
        } else if self.zoomed {
            cx.emit(Event::ZoomOut);
        }
    }

    pub fn activate_item(
        &mut self,
        index: usize,
        activate_pane: bool,
        focus_item: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use NavigationMode::{GoingBack, GoingForward};
        if index < self.items.len() {
            let prev_active_item_ix = mem::replace(&mut self.active_item_index, index);
            if (prev_active_item_ix != self.active_item_index
                || matches!(self.nav_history.mode(), GoingBack | GoingForward))
                && let Some(prev_item) = self.items.get(prev_active_item_ix)
            {
                let prev_item = prev_item.boxed_clone();
                let mut nav_history = self.nav_history.clone();
                let mode = nav_history.mode();
                let preview_item_id = nav_history.0.lock().preview_item_id;
                window.defer(cx, move |window, cx| {
                    let current_mode = nav_history.mode();
                    let current_preview_item_id =
                        mem::replace(&mut nav_history.0.lock().preview_item_id, preview_item_id);
                    nav_history.set_mode(mode);
                    prev_item.deactivated(window, cx);
                    nav_history.set_mode(current_mode);
                    nav_history.0.lock().preview_item_id = current_preview_item_id;
                });
            }
            self.update_history(index);
            self.update_toolbar(window, cx);
            self.update_status_bar(window, cx);

            if focus_item {
                self.focus_active_item(window, cx);
            }

            cx.emit(Event::ActivateItem {
                local: activate_pane,
                focus_changed: focus_item,
            });

            self.update_active_tab(index);
            self.observe_active_item(cx);
            cx.notify();
        }
    }

    fn update_active_tab(&mut self, index: usize) {
        if !self.is_tab_pinned(index) {
            self.suppress_scroll = false;
            self.tab_bar_scroll_handle
                .scroll_to_item(index - self.pinned_tab_count);
        }
    }

    fn update_history(&mut self, index: usize) {
        if let Some(newly_active_item) = self.items.get(index) {
            self.activation_history
                .retain(|entry| entry.entity_id != newly_active_item.item_id());
            self.activation_history.push(ActivationHistoryEntry {
                entity_id: newly_active_item.item_id(),
                timestamp: self
                    .next_activation_timestamp
                    .fetch_add(1, Ordering::SeqCst),
            });
        }
    }

    pub fn activate_previous_item(
        &mut self,
        action: &ActivatePreviousItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut index = self.active_item_index;
        if index > 0 {
            index -= 1;
        } else if action.wrap_around && !self.items.is_empty() {
            index = self.items.len() - 1;
        }
        self.activate_item(index, true, true, window, cx);
    }

    pub fn activate_next_item(
        &mut self,
        action: &ActivateNextItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut index = self.active_item_index;
        if index + 1 < self.items.len() {
            index += 1;
        } else if action.wrap_around {
            index = 0;
        }
        self.activate_item(index, true, true, window, cx);
    }

    pub fn swap_item_left(
        &mut self,
        _: &SwapItemLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.active_item_index;
        if index == 0 {
            return;
        }

        self.items.swap(index, index - 1);
        self.activate_item(index - 1, true, true, window, cx);
    }

    pub fn swap_item_right(
        &mut self,
        _: &SwapItemRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.active_item_index;
        if index + 1 >= self.items.len() {
            return;
        }

        self.items.swap(index, index + 1);
        self.activate_item(index + 1, true, true, window, cx);
    }

    pub fn activate_last_item(
        &mut self,
        _: &ActivateLastItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.items.len().saturating_sub(1);
        self.activate_item(index, true, true, window, cx);
    }

    pub fn close_active_item(
        &mut self,
        action: &CloseActiveItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.items.is_empty() {
            // Close the window when there's no active items to close, if configured
            if WorkspaceSettings::get_global(cx)
                .when_closing_with_no_tabs
                .should_close()
            {
                window.dispatch_action(Box::new(CloseWindow), cx);
            }

            return Task::ready(Ok(()));
        }
        if self.is_tab_pinned(self.active_item_index) && !action.close_pinned {
            // Activate any non-pinned tab in same pane
            let non_pinned_tab_index = self
                .items()
                .enumerate()
                .find(|(index, _item)| !self.is_tab_pinned(*index))
                .map(|(index, _item)| index);
            if let Some(index) = non_pinned_tab_index {
                self.activate_item(index, false, false, window, cx);
                return Task::ready(Ok(()));
            }

            // Activate any non-pinned tab in different pane
            let current_pane = cx.entity();
            cx.defer_in(window, move |this, window, cx| {
                this.workspace
                    .update(cx, |workspace, cx| {
                        let panes = workspace.center.panes();
                        let pane_with_unpinned_tab = panes.iter().find(|pane| {
                            if **pane == &current_pane {
                                return false;
                            }
                            pane.read(cx).has_unpinned_tabs()
                        });
                        if let Some(pane) = pane_with_unpinned_tab {
                            pane.update(cx, |pane, cx| pane.activate_unpinned_tab(window, cx));
                        }
                    })
                    .ok();
            });

            return Task::ready(Ok(()));
        };

        let active_item_id = self.active_item_id();

        self.close_item_by_id(
            active_item_id,
            action.save_intent.unwrap_or(SaveIntent::Close),
            window,
            cx,
        )
    }

    pub fn close_item_by_id(
        &mut self,
        item_id_to_close: EntityId,
        save_intent: SaveIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.close_items(window, cx, save_intent, &move |view_id| {
            view_id == item_id_to_close
        })
    }

    pub fn close_items_for_project_path(
        &mut self,
        project_path: &ProjectPath,
        save_intent: SaveIntent,
        close_pinned: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let pinned_item_ids = self.pinned_item_ids();
        let project_path = project_path.clone();
        self.close_items_where(
            window,
            cx,
            save_intent,
            &move |item_id| close_pinned || !pinned_item_ids.contains(&item_id),
            move |item, cx| item.single_file_project_path(cx).as_ref() == Some(&project_path),
        )
    }

    pub fn close_other_items(
        &mut self,
        action: &CloseOtherItems,
        target_item_id: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.items.is_empty() {
            return Task::ready(Ok(()));
        }

        let active_item_id = match target_item_id {
            Some(result) => result,
            None => self.active_item_id(),
        };

        self.unpreview_item_if_preview(active_item_id);

        let pinned_item_ids = self.pinned_item_ids();

        self.close_items(
            window,
            cx,
            action.save_intent.unwrap_or(SaveIntent::Close),
            &move |item_id| {
                item_id != active_item_id
                    && (action.close_pinned || !pinned_item_ids.contains(&item_id))
            },
        )
    }

    pub fn close_multibuffer_items(
        &mut self,
        action: &CloseMultibufferItems,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.items.is_empty() {
            return Task::ready(Ok(()));
        }

        let pinned_item_ids = self.pinned_item_ids();

        self.close_items_where(
            window,
            cx,
            action.save_intent.unwrap_or(SaveIntent::Close),
            &move |item_id| action.close_pinned || !pinned_item_ids.contains(&item_id),
            |item, cx| item.buffer_kind(cx) == ItemBufferKind::Multibuffer,
        )
    }

    pub fn close_clean_items(
        &mut self,
        action: &CloseCleanItems,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.items.is_empty() {
            return Task::ready(Ok(()));
        }

        let pinned_item_ids = self.pinned_item_ids();

        self.close_items_where(
            window,
            cx,
            SaveIntent::Close,
            &move |item_id| action.close_pinned || !pinned_item_ids.contains(&item_id),
            |item, cx| !item.is_dirty(cx),
        )
    }

    pub fn close_items_to_the_left_by_id(
        &mut self,
        item_id: Option<EntityId>,
        action: &CloseItemsToTheLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.close_items_to_the_side_by_id(item_id, Side::Left, action.close_pinned, window, cx)
    }

    pub fn close_items_to_the_right_by_id(
        &mut self,
        item_id: Option<EntityId>,
        action: &CloseItemsToTheRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.close_items_to_the_side_by_id(item_id, Side::Right, action.close_pinned, window, cx)
    }

    pub fn close_items_to_the_side_by_id(
        &mut self,
        item_id: Option<EntityId>,
        side: Side,
        close_pinned: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.items.is_empty() {
            return Task::ready(Ok(()));
        }

        let item_id = item_id.unwrap_or_else(|| self.active_item_id());
        let to_the_side_item_ids = self.to_the_side_item_ids(item_id, side);
        let pinned_item_ids = self.pinned_item_ids();

        self.close_items(window, cx, SaveIntent::Close, &move |item_id| {
            to_the_side_item_ids.contains(&item_id)
                && (close_pinned || !pinned_item_ids.contains(&item_id))
        })
    }

    pub fn close_all_items(
        &mut self,
        action: &CloseAllItems,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.items.is_empty() {
            return Task::ready(Ok(()));
        }

        let pinned_item_ids = self.pinned_item_ids();

        self.close_items(
            window,
            cx,
            action.save_intent.unwrap_or(SaveIntent::Close),
            &|item_id| action.close_pinned || !pinned_item_ids.contains(&item_id),
        )
    }

    fn close_items_on_item_open(pane: &Entity<Pane>, window: &mut Window, cx: &mut App) {
        let target = pane.read(cx).max_tabs.map(|m| m.get());
        let protect_active_item = false;
        Self::close_items_to_target_count(pane, target, protect_active_item, window, cx);
    }

    fn close_items_on_settings_change(pane: &Entity<Pane>, window: &mut Window, cx: &mut App) {
        let target = pane.read(cx).max_tabs.map(|m| m.get() + 1);
        // The active item in this case is the settings.json file, which should be protected from being closed
        let protect_active_item = true;
        Self::close_items_to_target_count(pane, target, protect_active_item, window, cx);
    }

    fn close_items_to_target_count(
        pane: &Entity<Pane>,
        target_count: Option<usize>,
        protect_active_item: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(target_count) = target_count else {
            return;
        };

        let items = pane.read(cx).items.clone();
        let dirty_item_ids = items
            .iter()
            .filter(|item| item.is_dirty(cx))
            .map(|item| item.item_id())
            .collect::<HashSet<_>>();
        pane.update(cx, |pane, cx| {
            pane.close_clean_items_to_target_count(
                target_count,
                protect_active_item,
                &dirty_item_ids,
                window,
                cx,
            )
        });
    }

    fn close_clean_items_to_target_count(
        &mut self,
        target_count: usize,
        protect_active_item: bool,
        dirty_item_ids: &HashSet<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut index_list = Vec::new();
        let mut items_len = self.items_len();
        let mut indexes: HashMap<EntityId, usize> = HashMap::default();
        let active_ix = self.active_item_index();

        for (index, item) in self.items.iter().enumerate() {
            indexes.insert(item.item_id(), index);
        }

        // Close least recently used items to reach target count.
        // The target count is allowed to be exceeded, as we protect pinned
        // items, dirty items, and sometimes, the active item.
        for entry in self.activation_history.iter() {
            if items_len < target_count {
                break;
            }

            let Some(&index) = indexes.get(&entry.entity_id) else {
                continue;
            };

            if protect_active_item && index == active_ix {
                continue;
            }

            if self
                .items
                .get(index)
                .is_some_and(|item| dirty_item_ids.contains(&item.item_id()))
            {
                continue;
            }

            if self.is_tab_pinned(index) {
                continue;
            }

            index_list.push(index);
            items_len -= 1;
        }
        // The sort and reverse is necessary since we remove items
        // using their index position, hence removing from the end
        // of the list first to avoid changing indexes.
        index_list.sort_unstable();
        index_list
            .iter()
            .rev()
            .for_each(|&index| self._remove_item(index, false, false, None, window, cx));
    }

    // Usually when you close an item that has unsaved changes, we prompt you to
    // save it. That said, if you still have the buffer open in a different pane
    // we can close this one without fear of losing data.
    pub fn skip_save_on_close(item: &dyn ItemHandle, workspace: &Workspace, cx: &App) -> bool {
        let mut dirty_project_item_ids = Vec::new();
        item.for_each_project_item(cx, &mut |project_item_id, project_item| {
            if project_item.is_dirty() {
                dirty_project_item_ids.push(project_item_id);
            }
        });
        if dirty_project_item_ids.is_empty() {
            return !(item.buffer_kind(cx) == ItemBufferKind::Singleton && item.is_dirty(cx));
        }

        for open_item in workspace.items(cx) {
            if open_item.item_id() == item.item_id() {
                continue;
            }
            if open_item.buffer_kind(cx) != ItemBufferKind::Singleton {
                continue;
            }
            let other_project_item_ids = open_item.project_item_model_ids(cx);
            dirty_project_item_ids.retain(|id| !other_project_item_ids.contains(id));
        }
        dirty_project_item_ids.is_empty()
    }

    pub(super) fn file_names_for_prompt(
        items: &mut dyn Iterator<Item = &Box<dyn ItemHandle>>,
        cx: &App,
    ) -> String {
        let mut file_names = BTreeSet::default();
        for item in items {
            item.for_each_project_item(cx, &mut |_, project_item| {
                if !project_item.is_dirty() {
                    return;
                }
                let filename = project_item
                    .project_path(cx)
                    .and_then(|path| path.path.file_name().map(ToOwned::to_owned));
                file_names.insert(filename.unwrap_or("untitled".to_string()));
            });
        }
        if file_names.len() > 6 {
            format!(
                "{}\n.. and {} more",
                file_names.iter().take(5).join("\n"),
                file_names.len() - 5
            )
        } else {
            file_names.into_iter().join("\n")
        }
    }

    pub fn close_items(
        &self,
        window: &mut Window,
        cx: &mut Context<Pane>,
        save_intent: SaveIntent,
        should_close: &dyn Fn(EntityId) -> bool,
    ) -> Task<Result<()>> {
        self.close_items_where(window, cx, save_intent, should_close, |_, _| true)
    }

    fn close_items_where(
        &self,
        window: &mut Window,
        cx: &mut Context<Pane>,
        mut save_intent: SaveIntent,
        should_close: &dyn Fn(EntityId) -> bool,
        item_filter: impl Fn(&dyn ItemHandle, &App) -> bool + 'static,
    ) -> Task<Result<()>> {
        // Find the items to close.
        let mut items_to_close = Vec::new();
        for item in &self.items {
            if should_close(item.item_id()) {
                items_to_close.push(item.boxed_clone());
            }
        }

        let active_item_id = self.active_item().map(|item| item.item_id());

        let workspace = self.workspace.clone();
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Ok(()));
        };
        cx.spawn_in(window, async move |pane, cx| {
            let items_to_close = cx.update(|_, cx| {
                let mut items_to_close = items_to_close
                    .into_iter()
                    .filter(|item| item_filter(item.as_ref(), cx))
                    .collect::<Vec<_>>();
                items_to_close.sort_by_key(|item| {
                    let path = item.project_path(cx);
                    // Put the currently active item at the end, because if the currently active item is not closed last
                    // closing the currently active item will cause the focus to switch to another item
                    // This will cause Zed to expand the content of the currently active item
                    //
                    // Beyond that sort in order of project path, with untitled files and multibuffers coming last.
                    (active_item_id == Some(item.item_id()), path.is_none(), path)
                });
                items_to_close
            })?;

            let dirty_items = workspace.read_with(cx, |workspace, cx| {
                items_to_close
                    .iter()
                    .filter(|item| {
                        item.is_dirty(cx) && !Self::skip_save_on_close(item.as_ref(), workspace, cx)
                    })
                    .map(|item| item.boxed_clone())
                    .collect::<Vec<_>>()
            })?;

            if save_intent == SaveIntent::Close && dirty_items.len() > 1 {
                let detail =
                    cx.update(|_, cx| Self::file_names_for_prompt(&mut dirty_items.iter(), cx))?;
                let answer = pane.update_in(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Warning,
                        "Do you want to save changes to the following files?",
                        Some(&detail),
                        &["Save all", "Discard all", "Cancel"],
                        cx,
                    )
                })?;
                match answer.await {
                    Ok(0) => save_intent = SaveIntent::SaveAll,
                    Ok(1) => save_intent = SaveIntent::Skip,
                    Ok(2) => return Ok(()),
                    _ => {}
                }
            }

            for item_to_close in items_to_close {
                let mut should_close = true;
                let mut should_save = true;
                if save_intent == SaveIntent::Close
                    && workspace.read_with(cx, |workspace, cx| {
                        Self::skip_save_on_close(item_to_close.as_ref(), workspace, cx)
                    })?
                {
                    should_save = false;
                }

                if should_save {
                    let Some(pane_handle) = pane.upgrade() else {
                        return Ok(());
                    };
                    match Self::save_item(
                        project.clone(),
                        pane_handle,
                        &*item_to_close,
                        save_intent,
                        cx,
                    )
                    .await
                    {
                        Ok(success) => {
                            if !success {
                                should_close = false;
                            }
                        }
                        Err(err) => {
                            let detail = cx.update(|_, cx| {
                                Self::file_names_for_prompt(&mut [&item_to_close].into_iter(), cx)
                            })?;
                            let answer = pane.update_in(cx, |_, window, cx| {
                                window.prompt(
                                    PromptLevel::Warning,
                                    &format!("Unable to save file: {err}"),
                                    Some(&detail),
                                    &["Close Without Saving", "Cancel"],
                                    cx,
                                )
                            })?;
                            match answer.await {
                                Ok(0) => {}
                                Ok(1..) | Err(_) => should_close = false,
                            }
                        }
                    }
                }

                // Remove the item from the pane.
                if should_close {
                    pane.update_in(cx, |pane, window, cx| {
                        pane.remove_item(item_to_close.item_id(), false, true, window, cx);
                    })
                    .ok();
                }
            }

            pane.update(cx, |_, cx| cx.notify()).ok();
            Ok(())
        })
    }

    pub fn take_active_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Box<dyn ItemHandle>> {
        let item = self.active_item()?;
        self.remove_item(item.item_id(), false, false, window, cx);
        Some(item)
    }

    pub fn remove_item(
        &mut self,
        item_id: EntityId,
        activate_pane: bool,
        close_pane_if_empty: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item_index) = self.index_for_item_id(item_id) else {
            return;
        };
        self._remove_item(
            item_index,
            activate_pane,
            close_pane_if_empty,
            None,
            window,
            cx,
        )
    }

    pub fn remove_item_and_focus_on_pane(
        &mut self,
        item_index: usize,
        activate_pane: bool,
        focus_on_pane_if_closed: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._remove_item(
            item_index,
            activate_pane,
            true,
            Some(focus_on_pane_if_closed),
            window,
            cx,
        )
    }

    fn _remove_item(
        &mut self,
        item_index: usize,
        activate_pane: bool,
        close_pane_if_empty: bool,
        focus_on_pane_if_closed: Option<Entity<Pane>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let activate_on_close = &ItemSettings::get_global(cx).activate_on_close;
        self.activation_history
            .retain(|entry| entry.entity_id != self.items[item_index].item_id());

        if self.is_tab_pinned(item_index) {
            self.pinned_tab_count -= 1;
        }
        if item_index == self.active_item_index {
            let left_neighbour_index = || item_index.min(self.items.len()).saturating_sub(1);
            let index_to_activate = match activate_on_close {
                ActivateOnClose::History => self
                    .activation_history
                    .pop()
                    .and_then(|last_activated_item| {
                        self.items.iter().enumerate().find_map(|(index, item)| {
                            (item.item_id() == last_activated_item.entity_id).then_some(index)
                        })
                    })
                    // We didn't have a valid activation history entry, so fallback
                    // to activating the item to the left
                    .unwrap_or_else(left_neighbour_index),
                ActivateOnClose::Neighbour => {
                    self.activation_history.pop();
                    if item_index + 1 < self.items.len() {
                        item_index + 1
                    } else {
                        item_index.saturating_sub(1)
                    }
                }
                ActivateOnClose::LeftNeighbour => {
                    self.activation_history.pop();
                    left_neighbour_index()
                }
            };

            let should_activate = activate_pane || self.has_focus(window, cx);
            if self.items.len() == 1 && should_activate {
                self.focus_handle.focus(window, cx);
            } else {
                self.activate_item(
                    index_to_activate,
                    should_activate,
                    should_activate,
                    window,
                    cx,
                );
            }
        }

        let item = self.items.remove(item_index);
        self.item_focus_handles.remove(&item.item_id());
        self.deactivate_removed_item(item.boxed_clone(), window, cx);

        cx.emit(Event::RemovedItem { item: item.clone() });
        if self.items.is_empty() && close_pane_if_empty {
            self.update_toolbar(window, cx);
            cx.emit(Event::Remove {
                focus_on_pane: focus_on_pane_if_closed,
            });
        }

        if item_index < self.active_item_index {
            self.active_item_index -= 1;
        }
        self.observe_active_item(cx);

        if self.is_active_preview_item(item.item_id()) {
            self.preview_item_id = None;
        }

        if self.zoom_out_on_close && self.items.is_empty() && close_pane_if_empty && self.zoomed {
            cx.emit(Event::ZoomOut);
        }

        cx.notify();
    }

    fn toggle_item_read_only(
        pane: &WeakEntity<Pane>,
        ix: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        let item = pane.upgrade().and_then(|pane| {
            pane.read(cx)
                .item_for_index(ix)
                .map(|item| item.boxed_clone())
        });
        if let Some(item) = item {
            item.toggle_read_only(window, cx);
        }
    }

    fn deactivate_removed_item(
        &self,
        item: Box<dyn ItemHandle>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut nav_history = self.nav_history.clone();
        let mode_when_emptied = self.items.is_empty().then(|| nav_history.mode());
        let preview_item_id = nav_history.0.lock().preview_item_id;
        window.defer(cx, move |window, cx| {
            let current_mode = nav_history.mode();
            let current_preview_item_id =
                mem::replace(&mut nav_history.0.lock().preview_item_id, preview_item_id);
            if let Some(mode) = mode_when_emptied {
                nav_history.set_mode(mode);
                item.deactivated(window, cx);
            }
            nav_history.set_mode(NavigationMode::ClosingItem);
            item.deactivated(window, cx);
            item.on_removed(cx);
            nav_history.set_mode(current_mode);
            nav_history.0.lock().preview_item_id = current_preview_item_id;

            let project_path = item.project_path(cx);
            let mut history = nav_history.0.lock();
            if let Some(project_path) = project_path {
                let abs_path = history
                    .paths_by_item
                    .get(&item.item_id())
                    .and_then(|(_, abs_path)| abs_path.clone());
                history
                    .paths_by_item
                    .insert(item.item_id(), (project_path, abs_path));
            } else {
                history.paths_by_item.remove(&item.item_id());
            }
            if history.preview_item_id == Some(item.item_id()) {
                history.preview_item_id = None;
            }
        });
    }

    pub async fn save_item(
        project: Entity<Project>,
        pane: Entity<Pane>,
        item: &dyn ItemHandle,
        save_intent: SaveIntent,
        cx: &mut AsyncWindowContext,
    ) -> Result<bool> {
        const CONFLICT_MESSAGE: &str = "This file has changed on disk since you started editing it. Do you want to overwrite it?";

        const DELETED_MESSAGE: &str = "This file has been deleted on disk since you started editing it. Do you want to recreate it?";

        let path_style = project.read_with(cx, |project, cx| project.path_style(cx));
        if save_intent == SaveIntent::Skip {
            let is_saveable_singleton = cx.update(|_window, cx| {
                item.can_save(cx) && item.buffer_kind(cx) == ItemBufferKind::Singleton
            })?;
            if is_saveable_singleton {
                cx.update(|window, cx| item.reload(project, window, cx))?
                    .await
                    .log_err();
            }
            return Ok(true);
        };
        let Some(item_ix) = pane.read_with(cx, |pane, _| pane.index_for_item(item)) else {
            return Ok(true);
        };

        if (save_intent == SaveIntent::Save
            || save_intent == SaveIntent::FormatAndSave
            || save_intent == SaveIntent::SaveWithoutFormat)
            && cx.update(|_window, cx| !item.capability(cx).editable())?
        {
            return Ok(true);
        }

        let (
            mut has_conflict,
            mut is_dirty,
            mut can_save,
            can_save_as,
            is_singleton,
            has_deleted_file,
        ) = cx.update(|_window, cx| {
            (
                item.has_conflict(cx),
                item.is_dirty(cx),
                item.can_save(cx),
                item.can_save_as(cx),
                item.buffer_kind(cx) == ItemBufferKind::Singleton,
                item.has_deleted_file(cx),
            )
        })?;

        // when saving a single buffer, we ignore whether or not it's dirty.
        if save_intent == SaveIntent::Save
            || save_intent == SaveIntent::FormatAndSave
            || save_intent == SaveIntent::SaveWithoutFormat
        {
            is_dirty = true;
        }

        if save_intent == SaveIntent::SaveAs {
            is_dirty = true;
            has_conflict = false;
            can_save = false;
        }

        if save_intent == SaveIntent::Overwrite {
            has_conflict = false;
        }

        let should_format = save_intent != SaveIntent::SaveWithoutFormat;
        let force_format = save_intent == SaveIntent::FormatAndSave;

        if has_conflict && can_save {
            if has_deleted_file && is_singleton {
                let answer = pane.update_in(cx, |pane, window, cx| {
                    pane.activate_item(item_ix, true, true, window, cx);
                    window.prompt(
                        PromptLevel::Warning,
                        DELETED_MESSAGE,
                        None,
                        &["Save", "Close", "Cancel"],
                        cx,
                    )
                })?;
                match answer.await {
                    Ok(0) => {
                        cx.update(|window, cx| {
                            item.save(
                                SaveOptions {
                                    overwrite: true,
                                    format: should_format,
                                    force_format,
                                    autosave: false,
                                },
                                project,
                                window,
                                cx,
                            )
                        })?
                        .await?
                    }
                    Ok(1) => {
                        pane.update_in(cx, |pane, window, cx| {
                            pane.remove_item(item.item_id(), false, true, window, cx)
                        })?;
                    }
                    _ => return Ok(false),
                }
                return Ok(true);
            } else {
                let answer = pane.update_in(cx, |pane, window, cx| {
                    pane.activate_item(item_ix, true, true, window, cx);
                    window.prompt(
                        PromptLevel::Warning,
                        CONFLICT_MESSAGE,
                        None,
                        &["Overwrite", "Discard Edits", "Cancel"],
                        cx,
                    )
                })?;
                match answer.await {
                    Ok(0) => {
                        cx.update(|window, cx| {
                            item.save(
                                SaveOptions {
                                    overwrite: true,
                                    format: should_format,
                                    force_format,
                                    autosave: false,
                                },
                                project,
                                window,
                                cx,
                            )
                        })?
                        .await?
                    }
                    Ok(1) => {
                        cx.update(|window, cx| item.reload(project, window, cx))?
                            .await?
                    }
                    _ => return Ok(false),
                }
            }
        } else if is_dirty && (can_save || can_save_as) {
            if save_intent == SaveIntent::Close {
                let will_autosave = cx.update(|_window, cx| {
                    item.can_autosave(cx)
                        && item.workspace_settings(cx).autosave.should_save_on_close()
                })?;
                if !will_autosave {
                    let item_id = item.item_id();
                    let project_path = cx.update(|_window, cx| item.project_path(cx))?;
                    let answer_task = pane.update_in(cx, |pane, window, cx| {
                        if pane.save_modals_spawned.insert(item_id) {
                            pane.activate_item(item_ix, true, true, window, cx);
                            let prompt = dirty_message_for(project_path, path_style);
                            Some(window.prompt(
                                PromptLevel::Warning,
                                &prompt,
                                None,
                                &["Save", "Don't Save", "Cancel"],
                                cx,
                            ))
                        } else {
                            None
                        }
                    })?;
                    if let Some(answer_task) = answer_task {
                        let answer = answer_task.await;
                        pane.update(cx, |pane, _| {
                            if !pane.save_modals_spawned.remove(&item_id) {
                                debug_panic!(
                                    "save modal was not present in spawned modals after awaiting for its answer"
                                )
                            }
                        });
                        match answer {
                            Ok(0) => {}
                            Ok(1) => {
                                // Don't save this file - reload from disk to discard changes
                                if let Some(item_can_save) =
                                    cx.update(|_window, cx| item.can_save(cx)).log_err()
                                {
                                    pane.update_in(cx, |pane, _, _| {
                                        if pane.is_tab_pinned(item_ix) && !item_can_save {
                                            pane.pinned_tab_count -= 1;
                                        }
                                    })
                                    .log_err();
                                }
                                if can_save && is_singleton {
                                    cx.update(|window, cx| {
                                        item.reload(project.clone(), window, cx)
                                    })?
                                    .await
                                    .log_err();
                                }
                                return Ok(true);
                            }
                            _ => return Ok(false), // Cancel
                        }
                    } else {
                        return Ok(false);
                    }
                }
            }

            if can_save {
                pane.update(cx, |pane, _| pane.unpreview_item_if_preview(item.item_id()));
                cx.update(|window, cx| {
                    item.save(
                        SaveOptions {
                            overwrite: save_intent == SaveIntent::Overwrite,
                            format: should_format,
                            force_format,
                            autosave: false,
                        },
                        project,
                        window,
                        cx,
                    )
                })?
                .await?;
            } else if can_save_as && is_singleton {
                let suggested_name =
                    cx.update(|_window, cx| item.suggested_filename(cx).to_string())?;
                let new_path = pane.update_in(cx, |pane, window, cx| {
                    pane.activate_item(item_ix, true, true, window, cx);
                    pane.workspace.update(cx, |workspace, cx| {
                        let lister = if workspace.project().read(cx).is_local() {
                            DirectoryLister::Local(
                                workspace.project().clone(),
                                workspace.app_state().fs.clone(),
                            )
                        } else {
                            DirectoryLister::Project(workspace.project().clone())
                        };
                        workspace.prompt_for_new_path(lister, Some(suggested_name), window, cx)
                    })
                })??;
                let Some(new_path) = new_path.await.ok().flatten().into_iter().flatten().next()
                else {
                    return Ok(false);
                };

                let expected = project
                    .read_with(cx, |project, cx| {
                        project.save_as_disk_state(new_path.clone(), cx)
                    })
                    .await?;

                let project_path = pane.update(cx, |pane, cx| {
                    pane.project
                        .update(cx, |project, cx| {
                            project.find_or_create_worktree(new_path, true, cx)
                        })
                        .ok()
                });
                let (save_task, new_path) = if let Some(project_path) = project_path {
                    let (worktree, path) = project_path.await?;
                    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
                    let new_path = ProjectPath { worktree_id, path };

                    cx.update(|window, cx| {
                        let save_task = item.save_as(
                            project.clone(),
                            new_path.clone(),
                            Some(expected),
                            window,
                            cx,
                        );
                        (save_task, new_path)
                    })?
                } else {
                    return Ok(false);
                };

                save_task.await?;

                // Views of the destination anywhere in the workspace, including ones
                // opened or moved while the save ran, keep a buffer that no longer
                // receives the file's updates once the saved item takes it over. They
                // may hold the only copy of unsaved edits, so only clean views that
                // still show that file through another buffer are closed.
                let saved_project_items =
                    pane.read_with(cx, |_, cx| item.project_item_model_ids(cx));
                let panes = pane.read_with(cx, |pane, cx| {
                    pane.workspace
                        .upgrade()
                        .map(|workspace| workspace.read(cx).panes().to_vec())
                        .unwrap_or_default()
                });
                for destination_pane in panes {
                    let destinations = destination_pane
                        .read_with(cx, |pane, _| pane.items().cloned().collect::<Vec<_>>());
                    let stale_destinations = cx.update(|_window, cx| {
                        destinations
                            .iter()
                            .filter(|destination| {
                                destination.item_id() != item.item_id()
                                    && destination.project_path(cx).as_ref() == Some(&new_path)
                                    && !destination.is_dirty(cx)
                                    && destination
                                        .project_item_model_ids(cx)
                                        .iter()
                                        .all(|id| !saved_project_items.contains(id))
                            })
                            .map(|destination| destination.item_id())
                            .collect::<Vec<_>>()
                    })?;
                    destination_pane.update_in(cx, |pane, window, cx| {
                        for destination_id in stale_destinations {
                            pane.remove_item(destination_id, false, false, window, cx);
                        }
                    })?;
                }
                if should_format {
                    pane.update(cx, |pane, _| pane.unpreview_item_if_preview(item.item_id()));
                    cx.update(|window, cx| {
                        item.save(
                            SaveOptions {
                                overwrite: false,
                                format: true,
                                autosave: false,
                                force_format,
                            },
                            project,
                            window,
                            cx,
                        )
                    })?
                    .await?;
                }
                return Ok(true);
            }
        }

        Ok(pane.update(cx, |_, cx| {
            cx.emit(Event::UserSavedItem {
                item: item.downgrade_item(),
                save_intent,
            });
            true
        }))
    }

    pub fn autosave_item(
        item: &dyn ItemHandle,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let format = !matches!(
            item.workspace_settings(cx).autosave,
            AutosaveSetting::AfterDelay { .. }
        );
        if item.can_autosave(cx) {
            item.save(
                SaveOptions {
                    overwrite: false,
                    format,
                    force_format: false,
                    autosave: true,
                },
                project,
                window,
                cx,
            )
        } else {
            Task::ready(Ok(()))
        }
    }

    pub fn focus_active_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active_item) = self.active_item() {
            self.focus_item_after_update(active_item, window, cx);
        }
    }

    pub fn split(
        &mut self,
        direction: SplitDirection,
        mode: SplitMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.items.len() <= 1 && mode == SplitMode::MovePane {
            // MovePane with only one pane present behaves like a SplitEmpty in the opposite direction
            let active_item = self.active_item();
            cx.emit(Event::Split {
                direction: direction.opposite(),
                mode: SplitMode::EmptyPane,
            });
            // ensure that we focus the moved pane
            // in this case we know that the window is the same as the active_item
            if let Some(active_item) = active_item {
                window.defer(cx, move |window, cx| {
                    let focus_handle = active_item.item_focus_handle(cx);
                    window.focus(&focus_handle, cx);
                });
            }
        } else {
            cx.emit(Event::Split { direction, mode });
        }
    }

    pub fn toolbar(&self) -> &Entity<Toolbar> {
        &self.toolbar
    }

    pub fn remove_navigation_history_paths(
        &mut self,
        project_paths: &HashSet<ProjectPath>,
        cx: &mut Context<Self>,
    ) {
        let open_item_ids = self
            .items
            .iter()
            .map(|item| item.item_id())
            .collect::<HashSet<_>>();
        let mut item_ids = HashSet::default();
        self.nav_history
            .for_each_entry(cx, &mut |entry, (path, _)| {
                if project_paths.contains(&path) && !open_item_ids.contains(&entry.item.id()) {
                    item_ids.insert(entry.item.id());
                }
            });
        if item_ids.is_empty() {
            return;
        }
        self.nav_history.remove_items(&item_ids);
        self.history_updated(cx);
    }

    pub fn handle_deleted_project_item(
        pane: &Entity<Pane>,
        entry_id: ProjectEntryId,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<()> {
        let items = pane.read(cx).items.clone();
        let item_id = items.iter().find_map(|item| {
            if item.buffer_kind(cx) == ItemBufferKind::Singleton
                && item.project_entry_ids(cx).as_slice() == [entry_id]
            {
                Some(item.item_id())
            } else {
                None
            }
        })?;

        pane.update(cx, |pane, cx| {
            pane.remove_item(item_id, false, true, window, cx);
            pane.nav_history.remove_item(item_id);
        });

        Some(())
    }

    pub fn update_toolbar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if mem::replace(&mut self.toolbar_update_pending, true) {
            return;
        }
        let pane = cx.entity();
        window.defer(cx, move |window, cx| {
            let (toolbar, active_item) = pane.update(cx, |pane, _| {
                pane.toolbar_update_pending = false;
                (pane.toolbar.clone(), pane.active_item())
            });
            Toolbar::set_active_item_for(&toolbar, active_item.as_deref(), window, cx);
        });
    }

    fn update_status_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let pane = cx.entity();

        window.defer(cx, move |window, cx| {
            let Ok(status_bar) =
                workspace.read_with(cx, |workspace, _| workspace.status_bar.clone())
            else {
                return;
            };

            status_bar.update(cx, move |status_bar, cx| {
                status_bar.set_active_pane(&pane, window, cx);
            });
        });
    }

    fn entry_abs_path(&self, entry: ProjectEntryId, cx: &App) -> Option<PathBuf> {
        let worktree = self
            .workspace
            .upgrade()?
            .read(cx)
            .project()
            .read(cx)
            .worktree_for_entry(entry, cx)?
            .read(cx);
        let entry = worktree.entry_for_id(entry)?;
        Some(match &entry.canonical_path {
            Some(canonical_path) => canonical_path.to_path_buf(),
            None => worktree.absolutize(&entry.path),
        })
    }

    pub fn icon_color(selected: bool) -> Color {
        if selected {
            Color::Default
        } else {
            Color::Muted
        }
    }

    fn toggle_pin_tab(&mut self, _: &TogglePinTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        let active_tab_ix = self.active_item_index();
        if self.is_tab_pinned(active_tab_ix) {
            self.unpin_tab_at(active_tab_ix, window, cx);
        } else {
            self.pin_tab_at(active_tab_ix, window, cx);
        }
    }

    fn unpin_all_tabs(&mut self, _: &UnpinAllTabs, window: &mut Window, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }

        let pinned_item_ids = self.pinned_item_ids().into_iter().rev();

        for pinned_item_id in pinned_item_ids {
            if let Some(ix) = self.index_for_item_id(pinned_item_id) {
                self.unpin_tab_at(ix, window, cx);
            }
        }
    }

    fn pin_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.change_tab_pin_state(ix, PinOperation::Pin, window, cx);
    }

    fn unpin_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.change_tab_pin_state(ix, PinOperation::Unpin, window, cx);
    }

    fn change_tab_pin_state(
        &mut self,
        ix: usize,
        operation: PinOperation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        maybe!({
            let pane = cx.entity();

            let destination_index = match operation {
                PinOperation::Pin => self.pinned_tab_count.min(ix),
                PinOperation::Unpin => self.pinned_tab_count.checked_sub(1)?,
            };

            let id = self.item_for_index(ix)?.item_id();
            let should_activate = ix == self.active_item_index;

            if matches!(operation, PinOperation::Pin) {
                self.unpreview_item_if_preview(id);
            }

            match operation {
                PinOperation::Pin => self.pinned_tab_count += 1,
                PinOperation::Unpin => self.pinned_tab_count -= 1,
            }

            if ix == destination_index {
                cx.notify();
            } else {
                self.workspace
                    .update(cx, |_, cx| {
                        cx.defer_in(window, move |_, window, cx| {
                            move_item(
                                &pane,
                                &pane,
                                id,
                                destination_index,
                                should_activate,
                                window,
                                cx,
                            );
                        });
                    })
                    .ok()?;
            }

            let event = match operation {
                PinOperation::Pin => Event::ItemPinned,
                PinOperation::Unpin => Event::ItemUnpinned,
            };

            cx.emit(event);

            Some(())
        });
    }

    fn is_tab_pinned(&self, ix: usize) -> bool {
        self.pinned_tab_count > ix
    }

    fn has_unpinned_tabs(&self) -> bool {
        self.pinned_tab_count < self.items.len()
    }

    fn activate_unpinned_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        let Some(index) = self
            .items()
            .enumerate()
            .find_map(|(index, _item)| (!self.is_tab_pinned(index)).then_some(index))
        else {
            return;
        };
        self.activate_item(index, true, true, window, cx);
    }

    fn tab_icon_element(
        &self,
        item: &dyn ItemHandle,
        is_active: bool,
        window: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let icon = item
            .tab_icon(window, cx)?
            .size(IconSize::Small)
            .color(Color::Muted);

        let item_diagnostic = item
            .project_path(cx)
            .and_then(|project_path| self.diagnostics.get(&project_path));

        let Some(diagnostic) = item_diagnostic else {
            return Some(icon.into_any_element());
        };

        let knockout_item_color = if is_active {
            cx.theme().colors().tab_active_background
        } else {
            cx.theme().colors().tab_bar_background
        };

        let (icon_decoration, icon_color) = if matches!(diagnostic, &DiagnosticSeverity::ERROR) {
            (IconDecorationKind::X, Color::Error)
        } else {
            (IconDecorationKind::Triangle, Color::Warning)
        };

        Some(
            DecoratedIcon::new(
                icon,
                Some(
                    IconDecoration::new(icon_decoration, knockout_item_color, cx)
                        .color(icon_color.color(cx))
                        .position(Point {
                            x: px(-2.),
                            y: px(-2.),
                        }),
                ),
            )
            .into_any_element(),
        )
    }
}

struct TabStrip {
    items: Vec<Box<dyn ItemHandle>>,
    active_item_index: usize,
    focus_handle: FocusHandle,
    can_drop_predicate: Option<Arc<dyn Fn(&dyn Any, &mut Window, &mut App) -> bool>>,
    details: OnceCell<Vec<usize>>,
}

impl TabStrip {
    fn detail(&self, ix: usize, window: &Window, cx: &App) -> usize {
        self.details
            .get_or_init(|| tab_details(&self.items, window, cx))
            .get(ix)
            .copied()
            .unwrap_or_default()
    }
}

#[derive(IntoElement)]
struct PaneTab {
    ix: usize,
    item: Box<dyn ItemHandle>,
    pane: Entity<Pane>,
    strip: Rc<TabStrip>,
    is_preview: bool,
    is_pinned: bool,
    on_click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>,
}

impl RenderOnce for PaneTab {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            ix,
            item,
            pane,
            strip,
            is_preview,
            is_pinned,
            on_click,
        } = self;
        let is_active = ix == strip.active_item_index;
        let detail = strip.detail(ix, window, cx);
        let dragged_tab =
            DraggedTab::new(pane.clone(), item.boxed_clone(), ix, detail, is_active, cx);
        let (deemphasized, icon) = {
            let pane = pane.read(cx);
            (
                !pane.has_focus(window, cx),
                pane.tab_icon_element(item.as_ref(), is_active, window, cx),
            )
        };

        let label = item.tab_content(
            TabContentParams {
                detail: Some(detail),
                selected: is_active,
                preview: is_preview,
                deemphasized,
                max_title_len: None,
                truncate_title_middle: false,
            },
            window,
            cx,
        );

        let settings = ItemSettings::get_global(cx);
        let close_side = &settings.close_position;
        let show_close_button = &settings.show_close_button;
        let indicator = render_item_indicator(item.boxed_clone(), cx);
        let tab_tooltip_content = item.tab_tooltip_content(cx);
        let item_id = item.item_id();
        let total_items = strip.items.len();
        let is_first_item = ix == 0;
        let is_last_item = ix + 1 == total_items;
        let position_relative_to_active_item = ix.cmp(&strip.active_item_index);
        let focus_handle = &strip.focus_handle;

        let read_only_toggle = |toggleable: bool| {
            IconButton::new("toggle_read_only", IconName::FileLock)
                .size(ButtonSize::None)
                .shape(IconButtonShape::Square)
                .icon_color(Color::Muted)
                .icon_size(IconSize::Small)
                .disabled(!toggleable)
                .tooltip(move |_, cx| {
                    if toggleable {
                        Tooltip::with_meta(
                            "Unlock Tab",
                            None,
                            "This will make this tab editable",
                            cx,
                        )
                    } else {
                        Tooltip::with_meta("Locked Tab", None, "This tab is read-only", cx)
                    }
                })
                .on_click({
                    let pane = pane.downgrade();
                    move |_, window, cx| Pane::toggle_item_read_only(&pane, ix, window, cx)
                })
        };

        let has_file_icon = icon.is_some();

        let capability = item.capability(cx);
        let can_toggle_read_only = item.read_only_toggle_buffer(cx).is_some();
        let tab = Tab::new(ix)
            .position(if is_first_item {
                TabPosition::First
            } else if is_last_item {
                TabPosition::Last
            } else {
                TabPosition::Middle(position_relative_to_active_item)
            })
            .close_side(match close_side {
                ClosePosition::Left => ui::TabCloseSide::Start,
                ClosePosition::Right => ui::TabCloseSide::End,
            })
            .toggle_state(is_active)
            .on_click(on_click)
            .on_aux_click(window.listener_for(
                &pane,
                move |pane: &mut Pane, event: &ClickEvent, window, cx| {
                    if !event.is_middle_click() || is_pinned {
                        return;
                    }

                    pane.close_item_by_id(item_id, SaveIntent::Close, window, cx)
                        .detach_and_log_err(cx);
                    cx.stop_propagation();
                },
            ))
            .on_drag(dragged_tab, |tab, _, _, cx| cx.new(|_| tab.clone()))
            .drag_over::<DraggedTab>(move |tab, dragged_tab: &DraggedTab, _, cx| {
                let mut styled_tab = tab
                    .bg(cx.theme().colors().drop_target_background)
                    .border_color(cx.theme().colors().drop_target_border)
                    .border_0();

                if ix < dragged_tab.ix {
                    styled_tab = styled_tab.border_l_2();
                } else if ix > dragged_tab.ix {
                    styled_tab = styled_tab.border_r_2();
                }

                styled_tab
            })
            .drag_over::<DraggedSelection>(|tab, _, _, cx| {
                tab.bg(cx.theme().colors().drop_target_background)
            })
            .when_some(strip.can_drop_predicate.clone(), |this, p| {
                this.can_drop(move |a, window, cx| p(a, window, cx))
            })
            .on_drop(window.listener_for(
                &pane,
                move |this, dragged_tab: &DraggedTab, window, cx| {
                    this.drag_split_direction = None;
                    this.handle_tab_drop(dragged_tab, ix, false, window, cx)
                },
            ))
            .on_drop(window.listener_for(
                &pane,
                move |this, selection: &DraggedSelection, window, cx| {
                    this.drag_split_direction = None;
                    this.handle_dragged_selection_drop(selection, Some(ix), window, cx)
                },
            ))
            .on_drop(window.listener_for(&pane, move |this, paths, window, cx| {
                this.drag_split_direction = None;
                this.handle_external_paths_drop(paths, window, cx)
            }))
            .start_slot::<Indicator>(indicator)
            .map(|this| {
                let end_slot_action: &'static dyn Action;
                let end_slot_tooltip_text: &'static str;
                let end_slot = if is_pinned {
                    end_slot_action = &TogglePinTab;
                    end_slot_tooltip_text = "Unpin Tab";
                    IconButton::new("unpin tab", IconName::Pin)
                        .shape(IconButtonShape::Square)
                        .icon_color(Color::Muted)
                        .size(ButtonSize::None)
                        .icon_size(IconSize::Small)
                        .on_click(window.listener_for(&pane, move |pane, _, window, cx| {
                            pane.unpin_tab_at(ix, window, cx);
                        }))
                } else {
                    end_slot_action = &CloseActiveItem {
                        save_intent: None,
                        close_pinned: false,
                    };
                    end_slot_tooltip_text = "Close Tab";
                    match show_close_button {
                        ShowCloseButton::Always => IconButton::new("close tab", IconName::Close),
                        ShowCloseButton::Hover => {
                            IconButton::new("close tab", IconName::Close).visible_on_hover("")
                        }
                        ShowCloseButton::Hidden => return this,
                    }
                    .shape(IconButtonShape::Square)
                    .icon_color(Color::Muted)
                    .size(ButtonSize::None)
                    .icon_size(IconSize::Small)
                    .on_click(window.listener_for(
                        &pane,
                        move |pane, _, window, cx| {
                            pane.close_item_by_id(item_id, SaveIntent::Close, window, cx)
                                .detach_and_log_err(cx);
                        },
                    ))
                }
                .map(|this| {
                    if is_active {
                        let focus_handle = focus_handle.clone();
                        this.tooltip(move |window, cx| {
                            Tooltip::for_action_in(
                                end_slot_tooltip_text,
                                end_slot_action,
                                &window.focused(cx).unwrap_or_else(|| focus_handle.clone()),
                                cx,
                            )
                        })
                    } else {
                        this.tooltip(Tooltip::text(end_slot_tooltip_text))
                    }
                });
                this.end_slot(end_slot)
            })
            .child(
                h_flex()
                    .id(("pane-tab-content", ix))
                    .gap_1()
                    .children(if let Some(icon) = icon {
                        Some(icon)
                    } else if can_toggle_read_only && !capability.editable() {
                        Some(read_only_toggle(capability == Capability::Read).into_any_element())
                    } else {
                        None
                    })
                    .child(label)
                    .map(|this| match tab_tooltip_content {
                        Some(TabTooltipContent::Text(text)) => {
                            if capability.editable() {
                                this.tooltip(Tooltip::text(text))
                            } else {
                                this.tooltip(move |_, cx| {
                                    let text = text.clone();
                                    Tooltip::with_meta(text, None, "Read-Only Tab", cx)
                                })
                            }
                        }
                        Some(TabTooltipContent::Custom(element_fn)) => {
                            this.tooltip(move |window, cx| element_fn(window, cx))
                        }
                        None => this,
                    })
                    .when(
                        can_toggle_read_only && capability == Capability::Read && has_file_icon,
                        |this| this.child(read_only_toggle(true)),
                    ),
            );

        let has_items_to_left = ix > 0;
        let has_items_to_right = !is_last_item;
        let pane = pane.downgrade();

        right_click_menu(ix)
            .trigger(|_, _, _| tab)
            .menu(move |window, cx| {
                let pane = pane.clone();
                let single_entry_to_resolve = (item.buffer_kind(cx) == ItemBufferKind::Singleton)
                    .then(|| item.project_entry_ids(cx).get(0).copied())
                    .flatten();
                let menu_context = item.item_focus_handle(cx);
                let tab_actions = item.tab_actions(cx);
                ContextMenu::build(window, cx, move |mut menu, window, cx| {
                    let close_active_item_action = CloseActiveItem {
                        save_intent: None,
                        close_pinned: true,
                    };
                    let close_inactive_items_action = CloseOtherItems {
                        save_intent: None,
                        close_pinned: false,
                    };
                    let close_multibuffers_action = CloseMultibufferItems {
                        save_intent: None,
                        close_pinned: false,
                    };
                    let close_items_to_the_left_action = CloseItemsToTheLeft {
                        close_pinned: false,
                    };
                    let close_items_to_the_right_action = CloseItemsToTheRight {
                        close_pinned: false,
                    };
                    let close_clean_items_action = CloseCleanItems {
                        close_pinned: false,
                    };
                    let close_all_items_action = CloseAllItems {
                        save_intent: None,
                        close_pinned: false,
                    };
                    if let Some(pane) = pane.upgrade() {
                        let items = &pane.read(cx).items;
                        let has_multibuffer_items = items
                            .iter()
                            .any(|item| item.buffer_kind(cx) == ItemBufferKind::Multibuffer);
                        let has_clean_items = items.iter().any(|item| !item.is_dirty(cx));
                        menu = menu
                            .entry(
                                "Close",
                                Some(Box::new(close_active_item_action)),
                                window.handler_for(&pane, move |pane, window, cx| {
                                    pane.close_item_by_id(item_id, SaveIntent::Close, window, cx)
                                        .detach_and_log_err(cx);
                                }),
                            )
                            .item(ContextMenuItem::Entry(
                                ContextMenuEntry::new("Close Others")
                                    .action(Box::new(close_inactive_items_action.clone()))
                                    .disabled(total_items == 1)
                                    .handler(window.handler_for(&pane, move |pane, window, cx| {
                                        pane.close_other_items(
                                            &close_inactive_items_action,
                                            Some(item_id),
                                            window,
                                            cx,
                                        )
                                        .detach_and_log_err(cx);
                                    })),
                            ))
                            // We make this optional, instead of using disabled as to not overwhelm the context menu unnecessarily
                            .extend(has_multibuffer_items.then(|| {
                                ContextMenuItem::Entry(
                                    ContextMenuEntry::new("Close Multibuffers")
                                        .action(Box::new(close_multibuffers_action.clone()))
                                        .handler(window.handler_for(
                                            &pane,
                                            move |pane, window, cx| {
                                                pane.close_multibuffer_items(
                                                    &close_multibuffers_action,
                                                    window,
                                                    cx,
                                                )
                                                .detach_and_log_err(cx);
                                            },
                                        )),
                                )
                            }))
                            .separator()
                            .item(ContextMenuItem::Entry(
                                ContextMenuEntry::new("Close Left")
                                    .action(Box::new(close_items_to_the_left_action.clone()))
                                    .disabled(!has_items_to_left)
                                    .handler(window.handler_for(&pane, move |pane, window, cx| {
                                        pane.close_items_to_the_left_by_id(
                                            Some(item_id),
                                            &close_items_to_the_left_action,
                                            window,
                                            cx,
                                        )
                                        .detach_and_log_err(cx);
                                    })),
                            ))
                            .item(ContextMenuItem::Entry(
                                ContextMenuEntry::new("Close Right")
                                    .action(Box::new(close_items_to_the_right_action.clone()))
                                    .disabled(!has_items_to_right)
                                    .handler(window.handler_for(&pane, move |pane, window, cx| {
                                        pane.close_items_to_the_right_by_id(
                                            Some(item_id),
                                            &close_items_to_the_right_action,
                                            window,
                                            cx,
                                        )
                                        .detach_and_log_err(cx);
                                    })),
                            ))
                            .separator()
                            .item(ContextMenuItem::Entry(
                                ContextMenuEntry::new("Close Clean")
                                    .action(Box::new(close_clean_items_action.clone()))
                                    .disabled(!has_clean_items)
                                    .handler(window.handler_for(&pane, move |pane, window, cx| {
                                        pane.close_clean_items(
                                            &close_clean_items_action,
                                            window,
                                            cx,
                                        )
                                        .detach_and_log_err(cx)
                                    })),
                            ))
                            .entry(
                                "Close All",
                                Some(Box::new(close_all_items_action.clone())),
                                window.handler_for(&pane, move |pane, window, cx| {
                                    pane.close_all_items(&close_all_items_action, window, cx)
                                        .detach_and_log_err(cx)
                                }),
                            );

                        let pin_tab_entries = |menu: ContextMenu| {
                            menu.separator().map(|this| {
                                if is_pinned {
                                    this.entry(
                                        "Unpin Tab",
                                        Some(TogglePinTab.boxed_clone()),
                                        window.handler_for(&pane, move |pane, window, cx| {
                                            pane.unpin_tab_at(ix, window, cx);
                                        }),
                                    )
                                } else {
                                    this.entry(
                                        "Pin Tab",
                                        Some(TogglePinTab.boxed_clone()),
                                        window.handler_for(&pane, move |pane, window, cx| {
                                            pane.pin_tab_at(ix, window, cx);
                                        }),
                                    )
                                }
                            })
                        };

                        if can_toggle_read_only && capability != Capability::ReadOnly {
                            let read_only_label = if capability.editable() {
                                "Make Tab Read-Only"
                            } else {
                                "Make Tab Editable"
                            };
                            let pane = pane.downgrade();
                            menu =
                                menu.separator()
                                    .entry(read_only_label, None, move |window, cx| {
                                        Pane::toggle_item_read_only(&pane, ix, window, cx)
                                    });
                        }

                        if let Some(entry) = single_entry_to_resolve {
                            let project_path = pane
                                .read(cx)
                                .item_for_entry(entry, cx)
                                .and_then(|item| item.project_path(cx));
                            let worktree = project_path.as_ref().and_then(|project_path| {
                                pane.read(cx)
                                    .project
                                    .upgrade()?
                                    .read(cx)
                                    .worktree_for_id(project_path.worktree_id, cx)
                            });
                            let has_relative_path = worktree.as_ref().is_some_and(|worktree| {
                                worktree
                                    .read(cx)
                                    .root_entry()
                                    .is_some_and(|entry| entry.is_dir())
                            });

                            let entry_abs_path = pane.read(cx).entry_abs_path(entry, cx);
                            let reveal_path = entry_abs_path.clone();
                            let parent_abs_path = entry_abs_path
                                .as_deref()
                                .and_then(|abs_path| Some(abs_path.parent()?.to_path_buf()));
                            let has_git_repo = project_path.as_ref().is_some_and(|project_path| {
                                pane.read(cx).project.upgrade().is_some_and(|project| {
                                    project
                                        .read(cx)
                                        .git_store()
                                        .read(cx)
                                        .repository_and_path_for_project_path(project_path, cx)
                                        .is_some()
                                })
                            });
                            let relative_path = project_path
                                .as_ref()
                                .map(|project_path| project_path.path.clone())
                                .filter(|_| has_relative_path);

                            let visible_in_project_panel = relative_path.is_some()
                                && worktree.is_some_and(|worktree| worktree.read(cx).is_visible());
                            let is_local = pane.read(cx).project.upgrade().is_some_and(|project| {
                                let project = project.read(cx);
                                project.is_local() || project.is_via_wsl_with_host_interop(cx)
                            });
                            let is_remote = pane
                                .read(cx)
                                .project
                                .upgrade()
                                .is_some_and(|project| project.read(cx).is_remote());

                            let entry_id = entry.to_proto();

                            menu = menu
                                .separator()
                                .when_some(entry_abs_path, |menu, abs_path| {
                                    menu.entry(
                                        "Copy Path",
                                        Some(Box::new(zed_actions::workspace::CopyPath)),
                                        window.handler_for(&pane, move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                abs_path.to_string_lossy().into_owned(),
                                            ));
                                        }),
                                    )
                                })
                                .when_some(relative_path, |menu, relative_path| {
                                    menu.entry(
                                        "Copy Relative Path",
                                        Some(Box::new(zed_actions::workspace::CopyRelativePath)),
                                        window.handler_for(&pane, move |this, _, cx| {
                                            let Some(project) = this.project.upgrade() else {
                                                return;
                                            };
                                            let path_style = project
                                                .update(cx, |project, cx| project.path_style(cx));
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                relative_path.display(path_style).to_string(),
                                            ));
                                        }),
                                    )
                                })
                                .when(has_git_repo, |menu| {
                                    menu.separator().when_some(
                                        project_path.clone(),
                                        |menu, project_path| {
                                            menu.entry(
                                                "Open File Permalink",
                                                Some(OpenFilePermalink.boxed_clone()),
                                                window.handler_for(&pane, {
                                                    let project_path = project_path.clone();
                                                    move |pane, window, cx| {
                                                        let Some(project) = pane.project.upgrade()
                                                        else {
                                                            return;
                                                        };
                                                        crate::open_file_permalink(
                                                            project,
                                                            project_path.clone(),
                                                            pane.workspace.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                }),
                                            )
                                            .entry(
                                                "Copy File Permalink",
                                                Some(CopyFilePermalink.boxed_clone()),
                                                window.handler_for(
                                                    &pane,
                                                    move |pane, window, cx| {
                                                        let Some(project) = pane.project.upgrade()
                                                        else {
                                                            return;
                                                        };
                                                        crate::copy_file_permalink(
                                                            project,
                                                            project_path.clone(),
                                                            pane.workspace.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ),
                                            )
                                        },
                                    )
                                })
                                .when(is_local, |menu| {
                                    menu.when_some(reveal_path, |menu, reveal_path| {
                                        menu.separator().entry(
                                            ui::utils::reveal_in_file_manager_label(is_remote),
                                            Some(Box::new(
                                                zed_actions::editor::RevealInFileManager,
                                            )),
                                            window.handler_for(&pane, move |pane, _, cx| {
                                                if let Some(project) = pane.project.upgrade() {
                                                    project.update(cx, |project, cx| {
                                                        project.reveal_path(&reveal_path, cx);
                                                    });
                                                } else {
                                                    cx.reveal_path(&reveal_path);
                                                }
                                            }),
                                        )
                                    })
                                })
                                .map(pin_tab_entries)
                                .when(visible_in_project_panel, |menu| {
                                    menu.entry(
                                        "Reveal In Project Panel",
                                        Some(Box::new(RevealInProjectPanel::default())),
                                        window.handler_for(&pane, move |pane, _, cx| {
                                            pane.project
                                                .update(cx, |_, cx| {
                                                    cx.emit(project::Event::RevealInProjectPanel(
                                                        ProjectEntryId::from_proto(entry_id),
                                                    ))
                                                })
                                                .ok();
                                        }),
                                    )
                                })
                                .when_some(parent_abs_path, |menu, parent_abs_path| {
                                    menu.entry(
                                        "Open in Terminal",
                                        Some(Box::new(OpenInTerminal)),
                                        window.handler_for(&pane, move |_, window, cx| {
                                            window.dispatch_action(
                                                OpenTerminal {
                                                    working_directory: parent_abs_path.clone(),
                                                    local: false,
                                                }
                                                .boxed_clone(),
                                                cx,
                                            );
                                        }),
                                    )
                                });
                        } else {
                            menu = menu.map(pin_tab_entries);
                        }
                    };

                    // Add custom item-specific actions
                    let mut tab_actions = tab_actions.entries().peekable();
                    if tab_actions.peek().is_some() {
                        menu = menu.separator();
                        for (label, action) in tab_actions {
                            menu = menu.action(label.clone(), action.boxed_clone());
                        }
                    }

                    menu.context(menu_context)
                })
            })
    }
}

impl Pane {
    fn pane_tab(
        &self,
        ix: usize,
        item: &dyn ItemHandle,
        strip: &Rc<TabStrip>,
        cx: &mut Context<Pane>,
    ) -> PaneTab {
        let item_id = item.item_id();
        let item_handle = item.boxed_clone();
        PaneTab {
            ix,
            item: item.boxed_clone(),
            pane: cx.entity(),
            strip: strip.clone(),
            is_preview: self.preview_item_id == Some(item_id),
            is_pinned: self.is_tab_pinned(ix),
            on_click: Box::new(cx.entity_listener(
                move |pane: Entity<Self>, event: &ClickEvent, window, cx| {
                    if event.click_count() > 1 {
                        pane.update(cx, |pane, _| pane.unpreview_item_if_preview(item_id));
                        let tab_actions = item_handle.tab_actions(cx);
                        if let Some(action) = tab_actions.double_click_action() {
                            // Dispatch action directly through the focus handle to avoid
                            // relay_action's intermediate focus step which can interfere
                            // with inline editors.
                            item_handle
                                .item_focus_handle(cx)
                                .dispatch_action(action, window, cx);
                            return;
                        }
                    }
                    pane.update(cx, |pane, cx| {
                        if let Some(ix) = pane.index_for_item_id(item_id) {
                            pane.activate_item(ix, true, true, window, cx)
                        }
                    });
                },
            )),
        }
    }

    fn render_tab_bar(&mut self, window: &mut Window, cx: &mut Context<Pane>) -> AnyElement {
        if self.workspace.upgrade().is_none() {
            return gpui::Empty.into_any();
        }

        let focus_handle = self.focus_handle.clone();

        let navigate_backward = IconButton::new("navigate_backward", IconName::ArrowLeft)
            .icon_size(IconSize::Small)
            .on_click({
                let entity = cx.entity();
                move |_, window, cx| {
                    entity.update(cx, |pane, cx| {
                        pane.navigate_backward(&Default::default(), window, cx)
                    })
                }
            })
            .disabled(!self.can_navigate_backward())
            .tooltip({
                let focus_handle = focus_handle.clone();
                move |window, cx| {
                    Tooltip::for_action_in(
                        "Go Back",
                        &GoBack,
                        &window.focused(cx).unwrap_or_else(|| focus_handle.clone()),
                        cx,
                    )
                }
            });

        let navigate_forward = IconButton::new("navigate_forward", IconName::ArrowRight)
            .icon_size(IconSize::Small)
            .on_click({
                let entity = cx.entity();
                move |_, window, cx| {
                    entity.update(cx, |pane, cx| {
                        pane.navigate_forward(&Default::default(), window, cx)
                    })
                }
            })
            .disabled(!self.can_navigate_forward())
            .tooltip({
                let focus_handle = focus_handle.clone();
                move |window, cx| {
                    Tooltip::for_action_in(
                        "Go Forward",
                        &GoForward,
                        &window.focused(cx).unwrap_or_else(|| focus_handle.clone()),
                        cx,
                    )
                }
            });

        let strip = Rc::new(TabStrip {
            items: self.items.clone(),
            active_item_index: self.active_item_index,
            focus_handle,
            can_drop_predicate: self.can_drop_predicate.clone(),
            details: OnceCell::new(),
        });
        let mut tab_items = self
            .items
            .iter()
            .enumerate()
            .map(|(ix, item)| self.pane_tab(ix, &**item, &strip, cx).into_any_element())
            .collect::<Vec<_>>();
        let tab_count = tab_items.len();
        if self.is_tab_pinned(tab_count) {
            log::warn!(
                "Pinned tab count ({}) exceeds actual tab count ({}). \
                This should not happen. If possible, add reproduction steps, \
                in a comment, to https://github.com/zed-industries/zed/issues/33342",
                self.pinned_tab_count,
                tab_count
            );
            self.pinned_tab_count = tab_count;
        }
        let unpinned_tabs = tab_items.split_off(self.pinned_tab_count);
        let pinned_tabs = tab_items;

        let tab_bar_settings = TabBarSettings::get_global(cx);
        let use_separate_rows = tab_bar_settings.show_pinned_tabs_in_separate_row;

        if use_separate_rows && !pinned_tabs.is_empty() && !unpinned_tabs.is_empty() {
            self.render_two_row_tab_bar(
                pinned_tabs,
                unpinned_tabs,
                tab_count,
                navigate_backward,
                navigate_forward,
                window,
                cx,
            )
        } else {
            self.render_single_row_tab_bar(
                pinned_tabs,
                unpinned_tabs,
                tab_count,
                navigate_backward,
                navigate_forward,
                window,
                cx,
            )
        }
    }

    fn configure_tab_bar_start(
        &mut self,
        tab_bar: TabBar,
        navigate_backward: IconButton,
        navigate_forward: IconButton,
        window: &mut Window,
        cx: &mut Context<Pane>,
    ) -> TabBar {
        tab_bar
            .when(
                self.display_nav_history_buttons.unwrap_or_default(),
                |tab_bar| {
                    tab_bar
                        .start_child(navigate_backward)
                        .start_child(navigate_forward)
                },
            )
            .map(|tab_bar| {
                if self.show_tab_bar_buttons {
                    let render_tab_buttons = self.render_tab_bar_buttons.clone();
                    let (left_children, right_children) = render_tab_buttons(self, window, cx);
                    tab_bar
                        .start_children(left_children)
                        .end_children(right_children)
                } else {
                    tab_bar
                }
            })
    }

    fn render_single_row_tab_bar(
        &mut self,
        pinned_tabs: Vec<AnyElement>,
        unpinned_tabs: Vec<AnyElement>,
        tab_count: usize,
        navigate_backward: IconButton,
        navigate_forward: IconButton,
        window: &mut Window,
        cx: &mut Context<Pane>,
    ) -> AnyElement {
        let tab_bar = self
            .configure_tab_bar_start(
                TabBar::new("tab_bar"),
                navigate_backward,
                navigate_forward,
                window,
                cx,
            )
            .children(pinned_tabs.len().ne(&0).then(|| {
                let max_scroll = self.tab_bar_scroll_handle.max_offset().x;
                // We need to check both because offset returns delta values even when the scroll handle is not scrollable
                let is_scrolled = self.tab_bar_scroll_handle.offset().x < px(0.);
                // Avoid flickering when max_offset is very small (< 2px).
                // The border adds 1-2px which can push max_offset back to 0, creating a loop.
                let is_scrollable = max_scroll > px(2.0);
                let has_active_unpinned_tab = self.active_item_index >= self.pinned_tab_count;
                h_flex()
                    .children(pinned_tabs)
                    .when(is_scrollable && is_scrolled, |this| {
                        this.when(has_active_unpinned_tab, |this| this.border_r_2())
                            .when(!has_active_unpinned_tab, |this| this.border_r_1())
                            .border_color(cx.theme().colors().border)
                    })
            }))
            .child(self.render_unpinned_tabs_container(unpinned_tabs, tab_count, cx));
        tab_bar.into_any_element()
    }

    fn render_two_row_tab_bar(
        &mut self,
        pinned_tabs: Vec<AnyElement>,
        unpinned_tabs: Vec<AnyElement>,
        tab_count: usize,
        navigate_backward: IconButton,
        navigate_forward: IconButton,
        window: &mut Window,
        cx: &mut Context<Pane>,
    ) -> AnyElement {
        let pinned_tab_bar = self
            .configure_tab_bar_start(
                TabBar::new("pinned_tab_bar"),
                navigate_backward,
                navigate_forward,
                window,
                cx,
            )
            .child(
                h_flex()
                    .id("pinned_tabs_row")
                    .debug_selector(|| "pinned_tabs_row".into())
                    .overflow_x_scroll()
                    .w_full()
                    .children(pinned_tabs)
                    .child(self.render_pinned_tab_bar_drop_target(cx)),
            );
        v_flex()
            .w_full()
            .flex_none()
            .child(pinned_tab_bar)
            .child(
                TabBar::new("unpinned_tab_bar").child(self.render_unpinned_tabs_container(
                    unpinned_tabs,
                    tab_count,
                    cx,
                )),
            )
            .into_any_element()
    }

    fn render_unpinned_tabs_container(
        &mut self,
        unpinned_tabs: Vec<AnyElement>,
        tab_count: usize,
        cx: &mut Context<Pane>,
    ) -> impl IntoElement {
        h_flex()
            .id("unpinned tabs")
            .overflow_x_scroll()
            .w_full()
            .track_scroll(&self.tab_bar_scroll_handle)
            .on_scroll(cx.listener(|this, _, _, _| {
                this.suppress_scroll = true;
            }))
            .children(unpinned_tabs)
            .child(self.render_tab_bar_drop_target(tab_count, cx))
    }

    fn render_tab_bar_drop_target(
        &self,
        tab_count: usize,
        cx: &mut Context<Pane>,
    ) -> impl IntoElement {
        div()
            .id("tab_bar_drop_target")
            .min_w_6()
            .h(Tab::container_height(cx))
            .flex_grow_1()
            // HACK: This empty child is currently necessary to force the drop target to appear
            // despite us setting a min width above.
            .child("")
            .drag_over::<DraggedTab>(|bar, _, _, cx| {
                bar.bg(cx.theme().colors().drop_target_background)
            })
            .drag_over::<DraggedSelection>(|bar, _, _, cx| {
                bar.bg(cx.theme().colors().drop_target_background)
            })
            .on_drop(
                cx.listener(move |this, dragged_tab: &DraggedTab, window, cx| {
                    this.drag_split_direction = None;
                    this.handle_tab_drop(dragged_tab, this.items.len(), false, window, cx)
                }),
            )
            .on_drop(
                cx.listener(move |this, selection: &DraggedSelection, window, cx| {
                    this.drag_split_direction = None;
                    this.handle_project_entry_drop(
                        &selection.active_selection.entry_id,
                        Some(tab_count),
                        window,
                        cx,
                    )
                }),
            )
            .on_drop(cx.listener(move |this, paths, window, cx| {
                this.drag_split_direction = None;
                this.handle_external_paths_drop(paths, window, cx)
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    window.dispatch_action(this.double_click_dispatch_action.boxed_clone(), cx);
                }
            }))
    }

    fn render_pinned_tab_bar_drop_target(&self, cx: &mut Context<Pane>) -> impl IntoElement {
        div()
            .id("pinned_tabs_border")
            .debug_selector(|| "pinned_tabs_border".into())
            .min_w_6()
            .h(Tab::container_height(cx))
            .flex_grow_1()
            .border_l_1()
            .border_color(cx.theme().colors().border)
            // HACK: This empty child is currently necessary to force the drop target to appear
            // despite us setting a min width above.
            .child("")
            .drag_over::<DraggedTab>(|bar, _, _, cx| {
                bar.bg(cx.theme().colors().drop_target_background)
            })
            .drag_over::<DraggedSelection>(|bar, _, _, cx| {
                bar.bg(cx.theme().colors().drop_target_background)
            })
            .on_drop(
                cx.listener(move |this, dragged_tab: &DraggedTab, window, cx| {
                    this.drag_split_direction = None;
                    this.handle_pinned_tab_bar_drop(dragged_tab, window, cx)
                }),
            )
            .on_drop(
                cx.listener(move |this, selection: &DraggedSelection, window, cx| {
                    this.drag_split_direction = None;
                    this.handle_project_entry_drop(
                        &selection.active_selection.entry_id,
                        Some(this.pinned_tab_count),
                        window,
                        cx,
                    )
                }),
            )
            .on_drop(cx.listener(move |this, paths, window, cx| {
                this.drag_split_direction = None;
                this.handle_external_paths_drop(paths, window, cx)
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    window.dispatch_action(this.double_click_dispatch_action.boxed_clone(), cx);
                }
            }))
    }

    pub fn set_zoomed(&mut self, zoomed: bool, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }

    pub fn is_zoomed(&self) -> bool {
        self.zoomed
    }

    fn handle_drag_move<T: 'static>(
        &mut self,
        event: &DragMoveEvent<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let can_split_predicate = self.can_split_predicate.take();
        let can_split = match &can_split_predicate {
            Some(can_split_predicate) => {
                can_split_predicate(self, event.dragged_item(), window, cx)
            }
            None => false,
        };
        self.can_split_predicate = can_split_predicate;
        if !can_split {
            return;
        }

        let rect = event.bounds.size;

        let size = event.bounds.size.width.min(event.bounds.size.height)
            * WorkspaceSettings::get_global(cx).drop_target_size;

        let relative_cursor = Point::new(
            event.event.position.x - event.bounds.left(),
            event.event.position.y - event.bounds.top(),
        );

        let direction = if relative_cursor.x < size
            || relative_cursor.x > rect.width - size
            || relative_cursor.y < size
            || relative_cursor.y > rect.height - size
        {
            [
                SplitDirection::Up,
                SplitDirection::Right,
                SplitDirection::Down,
                SplitDirection::Left,
            ]
            .iter()
            .min_by_key(|side| match side {
                SplitDirection::Up => relative_cursor.y,
                SplitDirection::Right => rect.width - relative_cursor.x,
                SplitDirection::Down => rect.height - relative_cursor.y,
                SplitDirection::Left => relative_cursor.x,
            })
            .cloned()
        } else {
            None
        };

        self.drag_split_direction = direction;
    }

    pub fn handle_tab_drop(
        &mut self,
        dragged_tab: &DraggedTab,
        ix: usize,
        is_pane_target: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_pane_target
            && ix == self.active_item_index
            && let Some(active_item) = self.active_item()
            && active_item.handle_drop(self, dragged_tab, window, cx)
        {
            return;
        }

        let mut to_pane = cx.entity();
        let split_direction = self.drag_split_direction;
        let item_id = dragged_tab.item.item_id();
        self.unpreview_item_if_preview(item_id);

        let is_clone = cfg!(target_os = "macos") && window.modifiers().alt
            || cfg!(not(target_os = "macos")) && window.modifiers().control;

        let from_pane = dragged_tab.pane.clone();

        self.workspace
            .update(cx, |_, cx| {
                cx.defer_in(window, move |workspace, window, cx| {
                    if let Some(split_direction) = split_direction {
                        to_pane = workspace.split_pane(to_pane, split_direction, window, cx);
                    }
                    let database_id = workspace.database_id();
                    let was_pinned_in_from_pane = from_pane.read_with(cx, |pane, _| {
                        pane.index_for_item_id(item_id)
                            .is_some_and(|ix| pane.is_tab_pinned(ix))
                    });
                    let to_pane_old_length = to_pane.read(cx).items.len();
                    if is_clone {
                        let Some(item) = from_pane
                            .read(cx)
                            .items()
                            .find(|item| item.item_id() == item_id)
                            .cloned()
                        else {
                            return;
                        };
                        if item.can_split(cx) {
                            let to_pane = to_pane.downgrade();
                            cx.spawn_in(window, async move |_, cx| {
                                let Some(task) = cx
                                    .update(|window, cx| {
                                        item.clone_on_split(database_id, window, cx)
                                    })
                                    .log_err()
                                else {
                                    return;
                                };
                                if let Some(item) = task.await
                                    && let Some(to_pane) = to_pane.upgrade()
                                {
                                    cx.update(|window, cx| {
                                        Pane::add_item(&to_pane, item, true, true, None, window, cx)
                                    })
                                    .ok();
                                }
                            })
                            .detach();
                        } else {
                            move_item(&from_pane, &to_pane, item_id, ix, true, window, cx);
                        }
                    } else {
                        move_item(&from_pane, &to_pane, item_id, ix, true, window, cx);
                    }
                    to_pane.update(cx, |this, _| {
                        if to_pane == from_pane {
                            let actual_ix = this
                                .items
                                .iter()
                                .position(|item| item.item_id() == item_id)
                                .unwrap_or(0);

                            let is_pinned_in_to_pane = this.is_tab_pinned(actual_ix);

                            if !was_pinned_in_from_pane && is_pinned_in_to_pane {
                                this.pinned_tab_count += 1;
                            } else if was_pinned_in_from_pane && !is_pinned_in_to_pane {
                                this.pinned_tab_count -= 1;
                            }
                        } else if this.items.len() >= to_pane_old_length {
                            let is_pinned_in_to_pane = this.is_tab_pinned(ix);
                            let item_created_pane = to_pane_old_length == 0;
                            let is_first_position = ix == 0;
                            let was_dropped_at_beginning = item_created_pane || is_first_position;
                            let should_remain_pinned = is_pinned_in_to_pane
                                || (was_pinned_in_from_pane && was_dropped_at_beginning);

                            if should_remain_pinned {
                                this.pinned_tab_count += 1;
                            }
                        }
                    });
                });
            })
            .log_err();
    }

    fn handle_pinned_tab_bar_drop(
        &mut self,
        dragged_tab: &DraggedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let item_id = dragged_tab.item.item_id();
        let pinned_count = self.pinned_tab_count;

        self.handle_tab_drop(dragged_tab, pinned_count, false, window, cx);

        let to_pane = cx.entity();

        self.workspace
            .update(cx, |_, cx| {
                cx.defer_in(window, move |_, _, cx| {
                    to_pane.update(cx, |this, cx| {
                        if let Some(actual_ix) = this.index_for_item_id(item_id) {
                            // If the tab ended up at or after pinned_tab_count, it's not pinned
                            // so we pin it now
                            if actual_ix >= this.pinned_tab_count {
                                let was_active = this.active_item_index == actual_ix;
                                let destination_ix = this.pinned_tab_count;

                                // Move item to pinned area if needed
                                if actual_ix != destination_ix {
                                    let item = this.items.remove(actual_ix);
                                    this.items.insert(destination_ix, item);

                                    // Update active_item_index to follow the moved item
                                    if was_active {
                                        this.active_item_index = destination_ix;
                                    } else if this.active_item_index > actual_ix
                                        && this.active_item_index <= destination_ix
                                    {
                                        // Item moved left past the active item
                                        this.active_item_index -= 1;
                                    } else if this.active_item_index >= destination_ix
                                        && this.active_item_index < actual_ix
                                    {
                                        // Item moved right past the active item
                                        this.active_item_index += 1;
                                    }
                                }
                                this.pinned_tab_count += 1;
                                cx.notify();
                            }
                        }
                    });
                });
            })
            .log_err();
    }

    fn handle_dragged_selection_drop(
        &mut self,
        dragged_selection: &DraggedSelection,
        dragged_onto: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_item) = self.active_item()
            && active_item.handle_drop(self, dragged_selection, window, cx)
        {
            return;
        }

        self.handle_project_entry_drop(
            &dragged_selection.active_selection.entry_id,
            dragged_onto,
            window,
            cx,
        );
    }

    fn handle_project_entry_drop(
        &mut self,
        project_entry_id: &ProjectEntryId,
        target: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_item) = self.active_item()
            && active_item.handle_drop(self, project_entry_id, window, cx)
        {
            return;
        }

        let mut to_pane = cx.entity();
        let split_direction = self.drag_split_direction;
        let project_entry_id = *project_entry_id;
        self.workspace
            .update(cx, |_, cx| {
                cx.defer_in(window, move |workspace, window, cx| {
                    if let Some(project_path) = workspace
                        .project()
                        .read(cx)
                        .path_for_entry(project_entry_id, cx)
                    {
                        let load_path_task = workspace.load_path(project_path.clone(), window, cx);
                        cx.spawn_in(window, async move |workspace, mut cx| {
                            if let Some((project_entry_id, build_item)) = load_path_task
                                .await
                                .notify_workspace_async_err(workspace.clone(), &mut cx)
                            {
                                let to_pane = workspace
                                    .update_in(cx, |workspace, window, cx| {
                                        if let Some(split_direction) = split_direction {
                                            to_pane = workspace.split_pane(
                                                to_pane,
                                                split_direction,
                                                window,
                                                cx,
                                            );
                                        }
                                        to_pane
                                    })
                                    .log_err()?;
                                let new_item_handle = cx
                                    .update(|window, cx| {
                                        Pane::open_item(
                                            &to_pane,
                                            project_entry_id,
                                            project_path,
                                            true,
                                            false,
                                            true,
                                            target,
                                            window,
                                            cx,
                                            build_item,
                                        )
                                    })
                                    .log_err()?;
                                to_pane
                                    .update_in(cx, |this, window, cx| {
                                        let Some(index) = this.index_for_item(&*new_item_handle)
                                        else {
                                            return;
                                        };

                                        if target.is_some_and(|target| this.is_tab_pinned(target)) {
                                            this.pin_tab_at(index, window, cx);
                                        }
                                    })
                                    .ok()?
                            }
                            Some(())
                        })
                        .detach();
                    };
                });
            })
            .log_err();
    }

    fn handle_external_paths_drop(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_item) = self.active_item()
            && active_item.handle_drop(self, paths, window, cx)
        {
            return;
        }

        let mut to_pane = cx.entity();
        let mut split_direction = self.drag_split_direction;
        let paths = paths.paths().to_vec();
        let (should_block, needs_wsl_translation) = self
            .workspace
            .update(cx, |workspace, cx| {
                let project = workspace.project().read(cx);

                if project.is_via_collab() {
                    workspace.show_error("Cannot drop files on a remote project", cx);
                    return (true, false);
                }
                if project.is_via_remote_server() {
                    if !project.is_via_wsl(cx) {
                        workspace.show_error(
                            "Cannot drop local files on a remote SSH/Docker project",
                            cx,
                        );
                        return (true, false);
                    }
                    return (false, true);
                }
                (false, false)
            })
            .unwrap_or((true, false));
        if should_block {
            return;
        }

        self.workspace
            .update(cx, |workspace, cx| {
                let fs = Arc::clone(workspace.project().read(cx).fs());
                let project = workspace.project().clone();
                cx.spawn_in(window, async move |workspace, cx| {
                    // `fs` is the host's file system even for remote projects, so probe the paths as they were dropped, before translating them to the remote's path style.
                    let mut is_file_checks = FuturesUnordered::new();
                    for path in &paths {
                        is_file_checks.push(fs.is_file(path))
                    }
                    let mut has_files_to_open = false;
                    while let Some(is_file) = is_file_checks.next().await {
                        if is_file {
                            has_files_to_open = true;
                            break;
                        }
                    }
                    drop(is_file_checks);
                    if !has_files_to_open {
                        split_direction = None;
                    }

                    let paths = if needs_wsl_translation {
                        let mut translated = Vec::with_capacity(paths.len());
                        for path in &paths {
                            log::debug!("dropped Windows path {}", path.display());
                            let fut = project.read_with(cx, |project, cx| {
                                project.try_windows_path_to_wsl(path, cx)
                            });
                            match fut.await {
                                Ok(wsl_path) => {
                                    log::debug!("translated to WSL path {}", wsl_path.display());
                                    translated.push(wsl_path);
                                }
                                Err(e) => log::warn!(
                                    "wslpath failed for {}: {e:#}, dropping this path",
                                    path.display()
                                ),
                            }
                        }
                        if translated.is_empty() && !paths.is_empty() {
                            workspace
                                .update_in(cx, |workspace, _, cx| {
                                    workspace.show_error(
                                        "Could not translate the dropped paths into WSL paths",
                                        cx,
                                    );
                                })
                                .ok();
                            return;
                        }
                        translated
                    } else {
                        paths
                    };

                    if let Ok((open_task, to_pane)) =
                        workspace.update_in(cx, |workspace, window, cx| {
                            if let Some(split_direction) = split_direction {
                                to_pane =
                                    workspace.split_pane(to_pane, split_direction, window, cx);
                            }
                            (
                                workspace.open_paths(
                                    paths,
                                    OpenOptions {
                                        visible: Some(OpenVisible::OnlyDirectories),
                                        ..Default::default()
                                    },
                                    Some(to_pane.downgrade()),
                                    window,
                                    cx,
                                ),
                                to_pane,
                            )
                        })
                    {
                        let opened_items: Vec<_> = open_task.await;
                        _ = workspace.update_in(cx, |workspace, window, cx| {
                            for item in opened_items.into_iter().flatten() {
                                if let Err(e) = item {
                                    workspace.show_error(format!("Error: {e}"), cx);
                                }
                            }
                            if to_pane.read(cx).items_len() == 0 {
                                workspace.remove_pane(to_pane, None, window, cx);
                            }
                        });
                    }
                })
                .detach();
            })
            .log_err();
    }

    pub fn display_nav_history_buttons(&mut self, display: Option<bool>) {
        self.display_nav_history_buttons = display;
    }

    fn pinned_item_ids(&self) -> Vec<EntityId> {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                if self.is_tab_pinned(index) {
                    return Some(item.item_id());
                }

                None
            })
            .collect()
    }

    fn to_the_side_item_ids(&self, item_id: EntityId, side: Side) -> Vec<EntityId> {
        match side {
            Side::Left => self
                .items()
                .take_while(|item| item.item_id() != item_id)
                .map(|item| item.item_id())
                .collect(),
            Side::Right => self
                .items()
                .rev()
                .take_while(|item| item.item_id() != item_id)
                .map(|item| item.item_id())
                .collect(),
        }
    }

    pub fn drag_split_direction(&self) -> Option<SplitDirection> {
        self.drag_split_direction
    }

    pub fn set_zoom_out_on_close(&mut self, zoom_out_on_close: bool) {
        self.zoom_out_on_close = zoom_out_on_close;
    }
}

fn default_render_tab_bar_buttons(
    pane: &mut Pane,
    window: &mut Window,
    cx: &mut Context<Pane>,
) -> (Option<AnyElement>, Option<AnyElement>) {
    if !pane.has_focus(window, cx) && !pane.context_menu_focused(window, cx) {
        return (None, None);
    }
    let (can_clone, can_split_move) = match pane.active_item() {
        Some(active_item) if active_item.can_split(cx) => (true, false),
        Some(_) => (false, pane.items_len() > 1),
        None => (false, false),
    };
    // Ideally we would return a vec of elements here to pass directly to the [TabBar]'s
    // `end_slot`, but due to needing a view here that isn't possible.
    let right_children = h_flex()
        // Instead we need to replicate the spacing from the [TabBar]'s `end_slot` here.
        .gap(DynamicSpacing::Base04.rems(cx))
        .child(
            PopoverMenu::new("pane-tab-bar-popover-menu")
                .trigger_with_tooltip(
                    IconButton::new("plus", IconName::Plus).icon_size(IconSize::Small),
                    Tooltip::text("New…"),
                )
                .anchor(Anchor::TopRight)
                .with_handle(pane.new_item_context_menu_handle.clone())
                .menu(move |window, cx| {
                    Some(ContextMenu::build(window, cx, |menu, _, _| {
                        menu.action("New File", NewFile.boxed_clone())
                            .action("Open File", ToggleFileFinder::default().boxed_clone())
                            .separator()
                            .action("Search Project", DeploySearch::default().boxed_clone())
                            .action("Search Symbols", ToggleProjectSymbols.boxed_clone())
                            .separator()
                            .action("New Terminal", NewTerminal::default().boxed_clone())
                            .action(
                                "New Center Terminal",
                                NewCenterTerminal::default().boxed_clone(),
                            )
                    }))
                }),
        )
        .child(
            PopoverMenu::new("pane-tab-bar-split")
                .trigger_with_tooltip(
                    IconButton::new("split", IconName::Split)
                        .icon_size(IconSize::Small)
                        .disabled(!can_clone && !can_split_move),
                    Tooltip::text("Split Pane"),
                )
                .anchor(Anchor::TopRight)
                .with_handle(pane.split_item_context_menu_handle.clone())
                .menu(move |window, cx| {
                    ContextMenu::build(window, cx, |menu, _, _| {
                        let mode = SplitMode::MovePane;
                        if can_split_move {
                            menu.action("Split Right", SplitRight { mode }.boxed_clone())
                                .action("Split Left", SplitLeft { mode }.boxed_clone())
                                .action("Split Up", SplitUp { mode }.boxed_clone())
                                .action("Split Down", SplitDown { mode }.boxed_clone())
                        } else {
                            menu.action("Split Right", SplitRight::default().boxed_clone())
                                .action("Split Left", SplitLeft::default().boxed_clone())
                                .action("Split Up", SplitUp::default().boxed_clone())
                                .action("Split Down", SplitDown::default().boxed_clone())
                        }
                    })
                    .into()
                }),
        )
        .child({
            let zoomed = pane.is_zoomed();
            IconButton::new("toggle_zoom", IconName::Maximize)
                .icon_size(IconSize::Small)
                .toggle_state(zoomed)
                .selected_icon(IconName::Minimize)
                .on_click(cx.listener(|pane, _, window, cx| {
                    pane.toggle_zoom(&crate::ToggleZoom, window, cx);
                }))
                .tooltip(move |_window, cx| {
                    Tooltip::for_action(
                        if zoomed { "Zoom Out" } else { "Zoom In" },
                        &ToggleZoom,
                        cx,
                    )
                })
        })
        .into_any_element()
        .into();
    (None, right_children)
}

impl Focusable for Pane {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Pane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("Pane");
        if self.active_item().is_none() {
            key_context.add("EmptyPane");
        }

        let should_display_tab_bar = self.should_display_tab_bar.clone();
        let display_tab_bar = should_display_tab_bar(window, cx);
        let Some(project) = self.project.upgrade() else {
            return div().track_focus(&self.focus_handle(cx)).into_any_element();
        };
        // WSL remotes accept dropped host files too, since their paths can be translated with `wslpath`; see `Pane::handle_external_paths_drop`.
        let accepts_external_paths = {
            let project = project.read(cx);
            project.is_local() || project.is_via_wsl(cx)
        };

        let root = v_flex()
            .track_focus(&self.focus_handle(cx))
            .size_full()
            .flex_none()
            .overflow_hidden()
            .on_action(cx.listener(|pane, split: &SplitLeft, window, cx| {
                pane.split(SplitDirection::Left, split.mode, window, cx)
            }))
            .on_action(cx.listener(|pane, split: &SplitUp, window, cx| {
                pane.split(SplitDirection::Up, split.mode, window, cx)
            }))
            .on_action(cx.listener(|pane, split: &SplitHorizontal, window, cx| {
                pane.split(SplitDirection::horizontal(cx), split.mode, window, cx)
            }))
            .on_action(cx.listener(|pane, split: &SplitVertical, window, cx| {
                pane.split(SplitDirection::vertical(cx), split.mode, window, cx)
            }))
            .on_action(cx.listener(|pane, split: &SplitRight, window, cx| {
                pane.split(SplitDirection::Right, split.mode, window, cx)
            }))
            .on_action(cx.listener(|pane, split: &SplitDown, window, cx| {
                pane.split(SplitDirection::Down, split.mode, window, cx)
            }))
            .on_action(cx.listener(|pane, _: &SplitAndMoveUp, window, cx| {
                pane.split(SplitDirection::Up, SplitMode::MovePane, window, cx)
            }))
            .on_action(cx.listener(|pane, _: &SplitAndMoveDown, window, cx| {
                pane.split(SplitDirection::Down, SplitMode::MovePane, window, cx)
            }))
            .on_action(cx.listener(|pane, _: &SplitAndMoveLeft, window, cx| {
                pane.split(SplitDirection::Left, SplitMode::MovePane, window, cx)
            }))
            .on_action(cx.listener(|pane, _: &SplitAndMoveRight, window, cx| {
                pane.split(SplitDirection::Right, SplitMode::MovePane, window, cx)
            }))
            .on_action(cx.listener(|_, _: &JoinIntoNext, _, cx| {
                cx.emit(Event::JoinIntoNext);
            }))
            .on_action(cx.listener(|_, _: &JoinAll, _, cx| {
                cx.emit(Event::JoinAll);
            }))
            .on_action(cx.listener(Pane::toggle_zoom))
            .on_action(cx.listener(Pane::zoom_in))
            .on_action(cx.listener(Pane::zoom_out))
            .on_action(cx.listener(Self::navigate_backward))
            .on_action(cx.listener(Self::navigate_forward))
            .on_action(cx.listener(Self::go_to_older_tag))
            .on_action(cx.listener(Self::go_to_newer_tag))
            .on_action(
                cx.listener(|pane: &mut Pane, action: &ActivateItem, window, cx| {
                    pane.activate_item(
                        action.0.min(pane.items.len().saturating_sub(1)),
                        true,
                        true,
                        window,
                        cx,
                    );
                }),
            )
            .on_action(cx.entity_listener(Self::alternate_file))
            .on_action(cx.listener(Self::activate_last_item))
            .on_action(cx.listener(Self::activate_previous_item))
            .on_action(cx.listener(Self::activate_next_item))
            .on_action(cx.listener(Self::swap_item_left))
            .on_action(cx.listener(Self::swap_item_right))
            .on_action(cx.listener(Self::toggle_pin_tab))
            .on_action(cx.listener(Self::unpin_all_tabs))
            .when(PreviewTabsSettings::get_global(cx).enabled, |this| {
                this.on_action(
                    cx.listener(|pane: &mut Pane, _: &TogglePreviewTab, window, cx| {
                        if let Some(active_item_id) = pane.active_item().map(|i| i.item_id()) {
                            if pane.is_active_preview_item(active_item_id) {
                                pane.unpreview_item_if_preview(active_item_id);
                            } else {
                                pane.replace_preview_item_id(active_item_id, window, cx);
                            }
                        }
                    }),
                )
            })
            .on_action(
                cx.listener(|pane: &mut Self, action: &CloseActiveItem, window, cx| {
                    pane.close_active_item(action, window, cx)
                        .detach_and_log_err(cx)
                }),
            )
            .on_action(
                cx.listener(|pane: &mut Self, action: &CloseOtherItems, window, cx| {
                    pane.close_other_items(action, None, window, cx)
                        .detach_and_log_err(cx);
                }),
            )
            .on_action(
                cx.listener(|pane: &mut Self, action: &CloseCleanItems, window, cx| {
                    pane.close_clean_items(action, window, cx)
                        .detach_and_log_err(cx)
                }),
            )
            .on_action(cx.listener(
                |pane: &mut Self, action: &CloseItemsToTheLeft, window, cx| {
                    pane.close_items_to_the_left_by_id(None, action, window, cx)
                        .detach_and_log_err(cx)
                },
            ))
            .on_action(cx.listener(
                |pane: &mut Self, action: &CloseItemsToTheRight, window, cx| {
                    pane.close_items_to_the_right_by_id(None, action, window, cx)
                        .detach_and_log_err(cx)
                },
            ))
            .on_action(
                cx.listener(|pane: &mut Self, action: &CloseAllItems, window, cx| {
                    pane.close_all_items(action, window, cx)
                        .detach_and_log_err(cx)
                }),
            )
            .on_action(cx.listener(
                |pane: &mut Self, action: &CloseMultibufferItems, window, cx| {
                    pane.close_multibuffer_items(action, window, cx)
                        .detach_and_log_err(cx)
                },
            ))
            .on_action(cx.entity_listener(
                |pane: Entity<Self>, action: &RevealInProjectPanel, _window, cx| {
                    let entry_id = action.entry_id.map(ProjectEntryId::from_proto);
                    let (project, active_item) = {
                        let pane = pane.read(cx);
                        (pane.project.clone(), pane.active_item())
                    };
                    let active_project_path = active_item.and_then(|item| item.project_path(cx));

                    project
                        .update(cx, |project, cx| {
                            let entry_id = entry_id.or_else(|| {
                                active_project_path
                                    .as_ref()
                                    .and_then(|path| project.entry_for_path(path, cx))
                                    .map(|entry| entry.id)
                            });
                            if let Some(entry_id) = entry_id
                                && project
                                    .worktree_for_entry(entry_id, cx)
                                    .is_some_and(|worktree| worktree.read(cx).is_visible())
                            {
                                return cx.emit(project::Event::RevealInProjectPanel(entry_id));
                            }

                            // When no entry is found, which is the case when
                            // working with an unsaved buffer, or the worktree
                            // is not visible, for example, a file that doesn't
                            // belong to an open project, we can't reveal the
                            // entry but we still want to activate the project
                            // panel.
                            cx.emit(project::Event::ActivateProjectPanel);
                        })
                        .log_err();
                },
            ))
            .on_action(cx.listener(|_, _: &menu::Cancel, window, cx| {
                if cx.stop_active_drag(window) {
                } else {
                    cx.propagate();
                }
            }))
            .when(self.active_item().is_some() && display_tab_bar, |pane| {
                pane.child((self.render_tab_bar.clone())(self, window, cx))
            })
            .child({
                let has_worktrees = project.read(cx).visible_worktrees(cx).next().is_some();
                // main content
                div()
                    .flex_1()
                    .relative()
                    .group("")
                    .overflow_hidden()
                    .on_drag_move::<DraggedTab>(cx.listener(Self::handle_drag_move))
                    .on_drag_move::<DraggedSelection>(cx.listener(Self::handle_drag_move))
                    .when(accepts_external_paths, |div| {
                        div.on_drag_move::<ExternalPaths>(cx.listener(Self::handle_drag_move))
                    })
                    .map(|div| {
                        if let Some(item) = self.active_item() {
                            div.id("pane_placeholder")
                                .v_flex()
                                .size_full()
                                .overflow_hidden()
                                .child(self.toolbar.clone())
                                .child(item.to_any_view())
                        } else {
                            let placeholder = div
                                .id("pane_placeholder")
                                .h_flex()
                                .size_full()
                                .justify_center()
                                .on_click(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| {
                                        if event.click_count() == 2 {
                                            window.dispatch_action(
                                                this.double_click_dispatch_action.boxed_clone(),
                                                cx,
                                            );
                                        }
                                    },
                                ));
                            if has_worktrees || !self.should_display_welcome_page {
                                placeholder
                            } else {
                                if self.welcome_page.is_none() {
                                    let workspace = self.workspace.clone();
                                    self.welcome_page = Some(cx.new(|cx| {
                                        crate::welcome::WelcomePage::new(
                                            workspace, true, window, cx,
                                        )
                                    }));
                                }
                                placeholder.child(self.welcome_page.clone().unwrap())
                            }
                        }
                        .focus_follows_mouse(self.focus_follows_mouse, cx)
                    })
                    .child(
                        // drag target
                        div()
                            .invisible()
                            .absolute()
                            .bg(cx.theme().colors().drop_target_background)
                            .group_drag_over::<DraggedTab>("", |style| style.visible())
                            .group_drag_over::<DraggedSelection>("", |style| style.visible())
                            .when(accepts_external_paths, |div| {
                                div.group_drag_over::<ExternalPaths>("", |style| style.visible())
                            })
                            .when_some(self.can_drop_predicate.clone(), |this, p| {
                                this.can_drop(move |a, window, cx| p(a, window, cx))
                            })
                            .on_drop(cx.entity_listener(
                                move |pane: Entity<Pane>, dragged_tab: &DraggedTab, window, cx| {
                                    let dragged_tab = DraggedTab {
                                        project_path: dragged_tab.item.project_path(cx),
                                        ..dragged_tab.clone()
                                    };
                                    pane.update(cx, |pane, cx| {
                                        pane.handle_tab_drop(
                                            &dragged_tab,
                                            pane.active_item_index(),
                                            true,
                                            window,
                                            cx,
                                        )
                                    })
                                },
                            ))
                            .on_drop(cx.listener(
                                move |this, selection: &DraggedSelection, window, cx| {
                                    this.handle_dragged_selection_drop(selection, None, window, cx)
                                },
                            ))
                            .on_drop(cx.listener(move |this, paths, window, cx| {
                                this.handle_external_paths_drop(paths, window, cx)
                            }))
                            .map(|div| {
                                let size = DefiniteLength::Fraction(0.5);
                                match self.drag_split_direction {
                                    None => div.top_0().right_0().bottom_0().left_0(),
                                    Some(SplitDirection::Up) => {
                                        div.top_0().left_0().right_0().h(size)
                                    }
                                    Some(SplitDirection::Down) => {
                                        div.left_0().bottom_0().right_0().h(size)
                                    }
                                    Some(SplitDirection::Left) => {
                                        div.top_0().left_0().bottom_0().w(size)
                                    }
                                    Some(SplitDirection::Right) => {
                                        div.top_0().bottom_0().right_0().w(size)
                                    }
                                }
                            }),
                    )
            })
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|pane, _, window, cx| {
                    if let Some(workspace) = pane.workspace.upgrade() {
                        let pane = cx.entity().downgrade();
                        window.defer(cx, move |window, cx| {
                            workspace.update(cx, |workspace, cx| {
                                workspace.go_back(pane, window, cx).detach_and_log_err(cx)
                            })
                        })
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|pane, _, window, cx| {
                    if let Some(workspace) = pane.workspace.upgrade() {
                        let pane = cx.entity().downgrade();
                        window.defer(cx, move |window, cx| {
                            workspace.update(cx, |workspace, cx| {
                                workspace
                                    .go_forward(pane, window, cx)
                                    .detach_and_log_err(cx)
                            })
                        })
                    }
                }),
            );

        PaneRoot {
            pane: cx.entity(),
            active_item: self.active_item(),
            toolbar: self.toolbar.clone(),
            key_context,
            root,
        }
        .into_any_element()
    }
}

#[derive(IntoElement)]
struct PaneRoot {
    pane: Entity<Pane>,
    active_item: Option<Box<dyn ItemHandle>>,
    toolbar: Entity<Toolbar>,
    key_context: KeyContext,
    root: Div,
}

impl RenderOnce for PaneRoot {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        if let Some(active_item) = self.active_item {
            let focus_handle = active_item.item_focus_handle(cx).downgrade();
            self.pane.update(cx, |pane, _| {
                if pane.index_for_item_id(active_item.item_id()).is_some() {
                    pane.item_focus_handles
                        .insert(active_item.item_id(), focus_handle);
                }
            });
        }
        let mut key_context = self.key_context;
        self.toolbar
            .read(cx)
            .contribute_context(&mut key_context, cx);
        self.root.key_context(key_context)
    }
}

impl ItemNavHistory {
    pub fn is_preview_item(&self) -> bool {
        self.history.0.lock().preview_item_id == Some(self.item.id())
    }

    pub fn push<D: 'static + Any + Send + Sync>(
        &mut self,
        data: Option<D>,
        row: Option<u32>,
        cx: &mut App,
    ) {
        if self
            .item
            .upgrade()
            .is_some_and(|item| item.include_in_nav_history())
        {
            let is_preview_item = self.is_preview_item();
            self.history
                .push(data, self.item.clone(), is_preview_item, row, cx);
        }
    }

    pub fn navigation_entry(&self, data: Option<Arc<dyn Any + Send + Sync>>) -> NavigationEntry {
        NavigationEntry {
            item: self.item.clone(),
            data,
            timestamp: 0,
            is_preview: self.is_preview_item(),
            row: None,
        }
    }

    pub fn push_tag(&mut self, origin: Option<NavigationEntry>, target: Option<NavigationEntry>) {
        if let (Some(origin_entry), Some(target_entry)) = (origin, target) {
            self.history.push_tag(origin_entry, target_entry);
        }
    }

    pub fn pop_backward(&mut self, cx: &mut App) -> Option<NavigationEntry> {
        self.history.pop(NavigationMode::GoingBack, cx)
    }

    pub(crate) fn push_path(
        &mut self,
        project_path: ProjectPath,
        absolute_path: PathBuf,
        cx: &mut App,
    ) {
        self.history
            .0
            .lock()
            .paths_by_item
            .insert(self.item.id(), (project_path, Some(absolute_path)));
        self.push::<()>(None, None, cx);
    }
}

impl NavHistory {
    pub fn for_each_entry(
        &self,
        cx: &App,
        f: &mut dyn FnMut(&NavigationEntry, (ProjectPath, Option<PathBuf>)),
    ) {
        let borrowed_history = self.0.lock();
        borrowed_history
            .forward_stack
            .iter()
            .chain(borrowed_history.backward_stack.iter())
            .chain(borrowed_history.closed_stack.iter())
            .for_each(|entry| {
                if let Some(project_and_abs_path) =
                    borrowed_history.paths_by_item.get(&entry.item.id())
                {
                    f(entry, project_and_abs_path.clone());
                } else if let Some(item) = entry.item.upgrade()
                    && let Some(path) = item.project_path(cx)
                {
                    f(entry, (path, None));
                }
            })
    }

    pub fn set_mode(&mut self, mode: NavigationMode) {
        self.0.lock().mode = mode;
    }

    pub fn mode(&self) -> NavigationMode {
        self.0.lock().mode
    }

    pub fn disable(&mut self) {
        self.0.lock().mode = NavigationMode::Disabled;
    }

    pub fn enable(&mut self) {
        self.0.lock().mode = NavigationMode::Normal;
    }

    pub fn clear(&mut self, cx: &mut App) {
        let mut state = self.0.lock();

        if state.backward_stack.is_empty()
            && state.forward_stack.is_empty()
            && state.closed_stack.is_empty()
            && state.paths_by_item.is_empty()
            && state.tag_stack.is_empty()
        {
            return;
        }

        state.mode = NavigationMode::Normal;
        state.backward_stack.clear();
        state.forward_stack.clear();
        state.closed_stack.clear();
        state.paths_by_item.clear();
        state.tag_stack.clear();
        state.tag_stack_pos = 0;
        state.did_update(cx);
    }

    pub fn pop(&mut self, mode: NavigationMode, cx: &mut App) -> Option<NavigationEntry> {
        let mut state = self.0.lock();
        let entry = match mode {
            NavigationMode::Normal | NavigationMode::Disabled | NavigationMode::ClosingItem => {
                return None;
            }
            NavigationMode::GoingBack => &mut state.backward_stack,
            NavigationMode::GoingForward => &mut state.forward_stack,
            NavigationMode::ReopeningClosedItem => &mut state.closed_stack,
        }
        .pop_back();
        if entry.is_some() {
            state.did_update(cx);
        }
        entry
    }

    pub fn push<D: 'static + Any + Send + Sync>(
        &mut self,
        data: Option<D>,
        item: Arc<dyn WeakItemHandle + Send + Sync>,
        is_preview: bool,
        row: Option<u32>,
        cx: &mut App,
    ) {
        let state = &mut *self.0.lock();
        let new_item_id = item.id();

        let is_same_location =
            |entry: &NavigationEntry| entry.item.id() == new_item_id && entry.row == row;

        match state.mode {
            NavigationMode::Disabled => {}
            NavigationMode::Normal | NavigationMode::ReopeningClosedItem => {
                state
                    .backward_stack
                    .retain(|entry| !is_same_location(entry));

                if state.backward_stack.len() >= MAX_NAVIGATION_HISTORY_LEN {
                    state.backward_stack.pop_front();
                }
                state.backward_stack.push_back(NavigationEntry {
                    item,
                    data: data.map(|data| Arc::new(data) as Arc<dyn Any + Send + Sync>),
                    timestamp: state.next_timestamp.fetch_add(1, Ordering::SeqCst),
                    is_preview,
                    row,
                });
                state.forward_stack.clear();
            }
            NavigationMode::GoingBack => {
                state.forward_stack.retain(|entry| !is_same_location(entry));

                if state.forward_stack.len() >= MAX_NAVIGATION_HISTORY_LEN {
                    state.forward_stack.pop_front();
                }
                state.forward_stack.push_back(NavigationEntry {
                    item,
                    data: data.map(|data| Arc::new(data) as Arc<dyn Any + Send + Sync>),
                    timestamp: state.next_timestamp.fetch_add(1, Ordering::SeqCst),
                    is_preview,
                    row,
                });
            }
            NavigationMode::GoingForward => {
                state
                    .backward_stack
                    .retain(|entry| !is_same_location(entry));

                if state.backward_stack.len() >= MAX_NAVIGATION_HISTORY_LEN {
                    state.backward_stack.pop_front();
                }
                state.backward_stack.push_back(NavigationEntry {
                    item,
                    data: data.map(|data| Arc::new(data) as Arc<dyn Any + Send + Sync>),
                    timestamp: state.next_timestamp.fetch_add(1, Ordering::SeqCst),
                    is_preview,
                    row,
                });
            }
            NavigationMode::ClosingItem if is_preview => return,
            NavigationMode::ClosingItem => {
                if state.closed_stack.len() >= MAX_NAVIGATION_HISTORY_LEN {
                    state.closed_stack.pop_front();
                }
                state.closed_stack.push_back(NavigationEntry {
                    item,
                    data: data.map(|data| Arc::new(data) as Arc<dyn Any + Send + Sync>),
                    timestamp: state.next_timestamp.fetch_add(1, Ordering::SeqCst),
                    is_preview,
                    row,
                });
            }
        }
        state.did_update(cx);
    }

    pub fn remove_item(&mut self, item_id: EntityId) {
        let mut state = self.0.lock();
        state.paths_by_item.remove(&item_id);
        state.retain_entries(|id| id != item_id);
    }

    pub fn remove_items(&mut self, item_ids: &HashSet<EntityId>) {
        let mut state = self.0.lock();
        for item_id in item_ids {
            state.paths_by_item.remove(item_id);
        }
        state.retain_entries(|id| !item_ids.contains(&id));
    }

    pub fn rename_item(
        &mut self,
        item_id: EntityId,
        project_path: ProjectPath,
        abs_path: Option<PathBuf>,
    ) {
        let mut state = self.0.lock();
        let path_for_item = state.paths_by_item.get_mut(&item_id);
        if let Some(path_for_item) = path_for_item {
            path_for_item.0 = project_path;
            path_for_item.1 = abs_path;
        }
    }

    pub fn path_for_item(&self, item_id: EntityId) -> Option<(ProjectPath, Option<PathBuf>)> {
        self.0.lock().paths_by_item.get(&item_id).cloned()
    }

    pub fn push_tag(&mut self, origin: NavigationEntry, target: NavigationEntry) {
        let mut state = self.0.lock();
        let truncate_to = state.tag_stack_pos;
        state.tag_stack.truncate(truncate_to);
        state.tag_stack.push_back(TagStackEntry { origin, target });
        state.tag_stack_pos = state.tag_stack.len();
    }

    pub fn pop_tag(&mut self, mode: TagNavigationMode) -> Option<NavigationEntry> {
        let mut state = self.0.lock();
        match mode {
            TagNavigationMode::Older => {
                if state.tag_stack_pos > 0 {
                    state.tag_stack_pos -= 1;
                    state
                        .tag_stack
                        .get(state.tag_stack_pos)
                        .map(|e| e.origin.clone())
                } else {
                    None
                }
            }
            TagNavigationMode::Newer => {
                let entry = state
                    .tag_stack
                    .get(state.tag_stack_pos)
                    .map(|e| e.target.clone());
                if state.tag_stack_pos < state.tag_stack.len() {
                    state.tag_stack_pos += 1;
                }
                entry
            }
        }
    }
}

impl NavHistoryState {
    pub fn did_update(&self, cx: &mut App) {
        if let Some(pane) = self.pane.upgrade() {
            cx.defer(move |cx| {
                pane.update(cx, |pane, cx| pane.history_updated(cx));
            });
        }
    }

    fn retain_entries(&mut self, retain: impl Fn(EntityId) -> bool) {
        self.backward_stack.retain(|entry| retain(entry.item.id()));
        self.forward_stack.retain(|entry| retain(entry.item.id()));
        self.closed_stack.retain(|entry| retain(entry.item.id()));
        let old_position = self.tag_stack_pos;
        let mut index = 0;
        self.tag_stack.retain(|entry| {
            let keep = retain(entry.origin.item.id()) && retain(entry.target.item.id());
            if index < old_position && !keep {
                self.tag_stack_pos -= 1;
            }
            index += 1;
            keep
        });
    }
}

fn dirty_message_for(buffer_path: Option<ProjectPath>, path_style: PathStyle) -> String {
    let path = buffer_path.as_ref().and_then(|p| {
        let path = p.path.display(path_style);
        if path.is_empty() { None } else { Some(path) }
    });
    match path {
        Some(path) => {
            let path = truncate_and_remove_front(&path, 80);
            format!(
                "{} contains unsaved edits. Do you want to save it?",
                MarkdownInlineCode(path.as_str())
            )
        }
        None => "This buffer contains unsaved edits. Do you want to save it?".to_string(),
    }
}

pub fn tab_details(items: &[Box<dyn ItemHandle>], _window: &Window, cx: &App) -> Vec<usize> {
    util::disambiguate::compute_disambiguation_details(items, |item, detail| {
        item.tab_content_text(detail, cx)
    })
}

pub fn render_item_indicator(item: Box<dyn ItemHandle>, cx: &App) -> Option<Indicator> {
    maybe!({
        let indicator_color = match (item.has_conflict(cx), item.is_dirty(cx)) {
            (true, _) => Color::Warning,
            (_, true) => Color::Accent,
            (false, false) => return None,
        };

        Some(Indicator::dot().color(indicator_color))
    })
}

impl Render for DraggedTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = ThemeSettings::get_global(cx).ui_font.clone();
        let label = self.item.tab_content(
            TabContentParams {
                detail: Some(self.detail),
                selected: false,
                preview: false,
                deemphasized: false,
                max_title_len: None,
                truncate_title_middle: false,
            },
            window,
            cx,
        );
        let icon =
            self.pane
                .read(cx)
                .tab_icon_element(self.item.as_ref(), self.is_active, window, cx);
        Tab::new("")
            .toggle_state(self.is_active)
            .children(icon)
            .child(label)
            .render(window, cx)
            .font(ui_font)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        iter::zip,
        num::NonZero,
        rc::Rc,
    };

    use super::*;
    use crate::{
        Member,
        item::{
            ItemEvent, TabActions,
            test::{HookBits, TestItem, TestProjectItem},
        },
        toolbar::{ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView},
    };
    use fs::Fs as _;
    use gpui::{
        AppContext, Axis, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
        PlatformInput, TestAppContext, VisualTestContext, size,
    };
    use project::FakeFs;
    use settings::SettingsStore;
    use theme::LoadThemes;
    use util::TryFutureExt;

    // drop_call_count is a Cell here because `handle_drop` takes &self, not &mut self.
    struct CustomDropHandlingItem {
        focus_handle: gpui::FocusHandle,
        drop_call_count: Cell<usize>,
        dropped_project_paths: RefCell<Vec<Option<ProjectPath>>>,
    }

    impl CustomDropHandlingItem {
        fn new(cx: &mut Context<Self>) -> Self {
            Self {
                focus_handle: cx.focus_handle(),
                drop_call_count: Cell::new(0),
                dropped_project_paths: RefCell::new(Vec::new()),
            }
        }

        fn drop_call_count(&self) -> usize {
            self.drop_call_count.get()
        }
    }

    impl EventEmitter<()> for CustomDropHandlingItem {}

    impl Focusable for CustomDropHandlingItem {
        fn focus_handle(&self, _cx: &App) -> gpui::FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl Render for CustomDropHandlingItem {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) -> impl gpui::IntoElement {
            gpui::Empty
        }
    }

    impl Item for CustomDropHandlingItem {
        type Event = ();

        fn tab_content_text(&self, _detail: usize, _cx: &App) -> gpui::SharedString {
            "custom_drop_handling_item".into()
        }

        fn handle_drop(
            &self,
            _active_pane: &Pane,
            dropped: &dyn std::any::Any,
            _window: &mut Window,
            _cx: &mut App,
        ) -> bool {
            let Some(dragged_tab) = dropped.downcast_ref::<DraggedTab>() else {
                return false;
            };
            self.drop_call_count.set(self.drop_call_count.get() + 1);
            self.dropped_project_paths
                .borrow_mut()
                .push(dragged_tab.project_path.clone());
            true
        }
    }

    struct SwappingFocusItem {
        pane: WeakEntity<Pane>,
        rendered_focus_handle: gpui::FocusHandle,
        unrendered_focus_handle: gpui::FocusHandle,
        swapped: bool,
        reads_pane: bool,
        pane_reads: Cell<usize>,
    }

    impl SwappingFocusItem {
        fn new(pane: WeakEntity<Pane>, cx: &mut Context<Self>) -> Self {
            Self {
                pane,
                rendered_focus_handle: cx.focus_handle(),
                unrendered_focus_handle: cx.focus_handle(),
                swapped: false,
                reads_pane: false,
                pane_reads: Cell::new(0),
            }
        }
    }

    impl EventEmitter<()> for SwappingFocusItem {}

    impl Focusable for SwappingFocusItem {
        fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
            if self.reads_pane
                && let Some(pane) = self.pane.upgrade()
            {
                pane.read(cx);
                self.pane_reads.set(self.pane_reads.get() + 1);
            }
            if self.swapped {
                self.unrendered_focus_handle.clone()
            } else {
                self.rendered_focus_handle.clone()
            }
        }
    }

    impl Render for SwappingFocusItem {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().track_focus(&self.rendered_focus_handle)
        }
    }

    impl Item for SwappingFocusItem {
        type Event = ();

        fn tab_content_text(&self, _detail: usize, _cx: &App) -> gpui::SharedString {
            "swapping_focus_item".into()
        }
    }

    #[gpui::test]
    async fn test_invalid_item_identity_deduplication(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(util::path!("/root"), serde_json::json!({ "file.bin": "" }))
            .await;
        let project = Project::test(fs, [util::path!("/root").as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let mut original_item_id = None;

        for replace_identity in [false, false, true] {
            if replace_identity {
                project.update(cx, |project, cx| {
                    let worktree_id = project.worktrees(cx).next().unwrap().read(cx).id();
                    project.remove_worktree(worktree_id, cx);
                });
                project
                    .update(cx, |project, cx| {
                        project.find_or_create_worktree(util::path!("/root"), true, cx)
                    })
                    .await
                    .unwrap();
            }

            let (item, expected_item_id, project_path) = cx.update(|window, cx| {
                let absolute_path = util::path!("/root/file.bin").as_ref();
                let (worktree, path) = project.read(cx).find_worktree(absolute_path, cx).unwrap();
                let project_path = ProjectPath {
                    worktree_id: worktree.read(cx).id(),
                    path,
                };
                let new_item = cx.new(|cx| {
                    InvalidItemView::new(
                        absolute_path,
                        true,
                        &anyhow::anyhow!("binary file"),
                        window,
                        cx,
                    )
                    .with_project_path(worktree, project_path.clone())
                });
                let expected_item_id = if replace_identity {
                    new_item.entity_id()
                } else {
                    *original_item_id.get_or_insert(new_item.entity_id())
                };
                let item = Pane::open_item(
                    &pane,
                    None,
                    project_path.clone(),
                    true,
                    false,
                    true,
                    None,
                    window,
                    cx,
                    Box::new(move |_, _, _| new_item.boxed_clone()),
                );
                (item, expected_item_id, project_path)
            });
            assert_eq!(item.item_id(), expected_item_id);
            cx.run_until_parked();
            pane.read_with(cx, |pane, cx| {
                assert_eq!(
                    pane.items().map(|item| item.item_id()).collect::<Vec<_>>(),
                    vec![expected_item_id],
                );
                assert_eq!(
                    pane.active_item().unwrap().project_path(cx),
                    Some(project_path)
                );
            });
        }
    }

    #[gpui::test]
    async fn test_remove_navigation_history_paths(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let [live, first_removed, second_removed, retained] = std::array::from_fn(|index| {
            cx.new(|cx| {
                TestItem::new(cx).with_project_items(&[TestProjectItem::new(
                    index as u64,
                    &format!("{index}.rs"),
                    cx,
                )])
            })
        });
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(live.clone()),
                false,
                false,
                None,
                window,
                cx,
            );
        });
        let entry = |item: &Entity<TestItem>| NavigationEntry {
            item: Arc::new(item.downgrade()),
            data: None,
            timestamp: 0,
            is_preview: false,
            row: None,
        };
        pane.update(cx, |pane, cx| {
            {
                let mut state = pane.nav_history.0.lock();
                let items = [&live, &first_removed, &second_removed, &retained];
                state.backward_stack = items.map(entry).into();
                state.forward_stack = state.backward_stack.clone();
                state.closed_stack = state.backward_stack.clone();
                for item in items {
                    state
                        .paths_by_item
                        .insert(item.entity_id(), (item.project_path(cx).unwrap(), None));
                }
            }
            let history = pane.nav_history_mut();
            history.push_tag(entry(&first_removed), entry(&second_removed));
            history.push_tag(entry(&live), entry(&retained));
            assert_eq!(
                history.pop_tag(TagNavigationMode::Older).unwrap().item.id(),
                live.entity_id()
            );
            let paths = [&live, &first_removed, &second_removed]
                .map(|item| item.project_path(cx).unwrap())
                .into_iter()
                .collect::<HashSet<_>>();
            pane.remove_navigation_history_paths(&paths, cx);
            {
                let state = pane.nav_history.0.lock();
                for stack in [
                    &state.backward_stack,
                    &state.forward_stack,
                    &state.closed_stack,
                ] {
                    assert_eq!(
                        stack
                            .iter()
                            .map(|entry| entry.item.id())
                            .collect::<Vec<_>>(),
                        vec![live.entity_id(), retained.entity_id()]
                    );
                }
                assert_eq!(state.paths_by_item.len(), 2);
            }
            assert_eq!(
                pane.nav_history_mut()
                    .pop_tag(TagNavigationMode::Newer)
                    .unwrap()
                    .item
                    .id(),
                retained.entity_id()
            );
        });
    }

    #[gpui::test]
    async fn test_add_item_capped_to_max_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        for i in 0..7 {
            add_labeled_item(&pane, format!("{}", i).as_str(), false, cx);
        }

        set_max_tabs(cx, Some(5));
        add_labeled_item(&pane, "7", false, cx);
        // Remove items to respect the max tab cap.
        assert_item_labels(&pane, ["3", "4", "5", "6", "7*"], cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, false, false, window, cx);
        });
        add_labeled_item(&pane, "X", false, cx);
        // Respect activation order.
        assert_item_labels(&pane, ["3", "X*", "5", "6", "7"], cx);

        for i in 0..7 {
            add_labeled_item(&pane, format!("D{}", i).as_str(), true, cx);
        }
        // Keeps dirty items, even over max tab cap.
        assert_item_labels(
            &pane,
            ["D0^", "D1^", "D2^", "D3^", "D4^", "D5^", "D6*^"],
            cx,
        );

        set_max_tabs(cx, None);
        for i in 0..7 {
            add_labeled_item(&pane, format!("N{}", i).as_str(), false, cx);
        }
        // No cap when max tabs is None.
        assert_item_labels(
            &pane,
            [
                "D0^", "D1^", "D2^", "D3^", "D4^", "D5^", "D6^", "N0", "N1", "N2", "N3", "N4",
                "N5", "N6*",
            ],
            cx,
        );
    }

    #[gpui::test]
    async fn test_reduce_max_tabs_closes_existing_items(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        let item_c = add_labeled_item(&pane, "C", false, cx);
        let item_d = add_labeled_item(&pane, "D", false, cx);
        add_labeled_item(&pane, "E", false, cx);
        add_labeled_item(&pane, "Settings", false, cx);
        assert_item_labels(&pane, ["A", "B", "C", "D", "E", "Settings*"], cx);

        set_max_tabs(cx, Some(5));
        assert_item_labels(&pane, ["B", "C", "D", "E", "Settings*"], cx);

        set_max_tabs(cx, Some(4));
        assert_item_labels(&pane, ["C", "D", "E", "Settings*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_d.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["C!", "D!", "E", "Settings*"], cx);

        set_max_tabs(cx, Some(2));
        assert_item_labels(&pane, ["C!", "D!", "Settings*"], cx);
    }

    #[gpui::test]
    async fn test_allow_pinning_dirty_item_at_max_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_max_tabs(cx, Some(1));
        let item_a = add_labeled_item(&pane, "A", true, cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A*^!"], cx);
    }

    #[gpui::test]
    async fn test_allow_pinning_non_dirty_item_at_max_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_max_tabs(cx, Some(1));
        let item_a = add_labeled_item(&pane, "A", false, cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A*!"], cx);
    }

    #[gpui::test]
    async fn test_pin_tabs_incrementally_at_max_capacity(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_max_tabs(cx, Some(3));

        let item_a = add_labeled_item(&pane, "A", false, cx);
        assert_item_labels(&pane, ["A*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A*!"], cx);

        let item_b = add_labeled_item(&pane, "B", false, cx);
        assert_item_labels(&pane, ["A!", "B*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B*!"], cx);

        let item_c = add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B!", "C*!"], cx);
    }

    #[gpui::test]
    async fn test_pin_tabs_left_to_right_after_opening_at_max_capacity(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_max_tabs(cx, Some(3));

        let item_a = add_labeled_item(&pane, "A", false, cx);
        assert_item_labels(&pane, ["A*"], cx);

        let item_b = add_labeled_item(&pane, "B", false, cx);
        assert_item_labels(&pane, ["A", "B*"], cx);

        let item_c = add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B!", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B!", "C*!"], cx);
    }

    #[gpui::test]
    async fn test_pin_tabs_right_to_left_after_opening_at_max_capacity(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_max_tabs(cx, Some(3));

        let item_a = add_labeled_item(&pane, "A", false, cx);
        assert_item_labels(&pane, ["A*"], cx);

        let item_b = add_labeled_item(&pane, "B", false, cx);
        assert_item_labels(&pane, ["A", "B*"], cx);

        let item_c = add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["C*!", "A", "B"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["C*!", "B!", "A"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["C*!", "B!", "A!"], cx);
    }

    #[gpui::test]
    async fn test_pinned_tabs_never_closed_at_max_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });

        let item_b = add_labeled_item(&pane, "B", false, cx);
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });

        add_labeled_item(&pane, "C", false, cx);
        add_labeled_item(&pane, "D", false, cx);
        add_labeled_item(&pane, "E", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "C", "D", "E*"], cx);

        set_max_tabs(cx, Some(3));
        add_labeled_item(&pane, "F", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "F*"], cx);

        add_labeled_item(&pane, "G", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "G*"], cx);

        add_labeled_item(&pane, "H", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "H*"], cx);
    }

    #[gpui::test]
    async fn test_always_allows_one_unpinned_item_over_max_tabs_regardless_of_pinned_count(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_max_tabs(cx, Some(3));

        let item_a = add_labeled_item(&pane, "A", false, cx);
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });

        let item_b = add_labeled_item(&pane, "B", false, cx);
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });

        let item_c = add_labeled_item(&pane, "C", false, cx);
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });

        assert_item_labels(&pane, ["A!", "B!", "C*!"], cx);

        let item_d = add_labeled_item(&pane, "D", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "C!", "D*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_d.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B!", "C!", "D*!"], cx);

        add_labeled_item(&pane, "E", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "C!", "D!", "E*"], cx);

        add_labeled_item(&pane, "F", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "C!", "D!", "F*"], cx);
    }

    #[gpui::test]
    async fn test_can_open_one_item_when_all_tabs_are_dirty_at_max(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_max_tabs(cx, Some(3));

        add_labeled_item(&pane, "A", true, cx);
        assert_item_labels(&pane, ["A*^"], cx);

        add_labeled_item(&pane, "B", true, cx);
        assert_item_labels(&pane, ["A^", "B*^"], cx);

        add_labeled_item(&pane, "C", true, cx);
        assert_item_labels(&pane, ["A^", "B^", "C*^"], cx);

        add_labeled_item(&pane, "D", false, cx);
        assert_item_labels(&pane, ["A^", "B^", "C^", "D*"], cx);

        add_labeled_item(&pane, "E", false, cx);
        assert_item_labels(&pane, ["A^", "B^", "C^", "E*"], cx);

        add_labeled_item(&pane, "F", false, cx);
        assert_item_labels(&pane, ["A^", "B^", "C^", "F*"], cx);

        add_labeled_item(&pane, "G", true, cx);
        assert_item_labels(&pane, ["A^", "B^", "C^", "G*^"], cx);
    }

    #[gpui::test]
    async fn test_toggle_pin_tab(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_labeled_items(&pane, ["A", "B*", "C"], cx);
        assert_item_labels(&pane, ["A", "B*", "C"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.toggle_pin_tab(&TogglePinTab, window, cx);
        });
        assert_item_labels(&pane, ["B*!", "A", "C"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.toggle_pin_tab(&TogglePinTab, window, cx);
        });
        assert_item_labels(&pane, ["B*", "A", "C"], cx);
    }

    #[gpui::test]
    async fn test_unpin_all_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Unpin all, in an empty pane
        pane.update_in(cx, |pane, window, cx| {
            pane.unpin_all_tabs(&UnpinAllTabs, window, cx);
        });

        assert_item_labels(&pane, [], cx);

        let item_a = add_labeled_item(&pane, "A", false, cx);
        let item_b = add_labeled_item(&pane, "B", false, cx);
        let item_c = add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        // Unpin all, when no tabs are pinned
        pane.update_in(cx, |pane, window, cx| {
            pane.unpin_all_tabs(&UnpinAllTabs, window, cx);
        });

        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        // Pin inactive tabs only
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B!", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.unpin_all_tabs(&UnpinAllTabs, window, cx);
        });

        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        // Pin all tabs
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B!", "C*!"], cx);

        // Activate middle tab
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(1, false, false, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B*!", "C!"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.unpin_all_tabs(&UnpinAllTabs, window, cx);
        });

        // Order has not changed
        assert_item_labels(&pane, ["A", "B*", "C"], cx);
    }

    #[gpui::test]
    async fn test_separate_pinned_row_disabled_by_default(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);

        // Pin one tab
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B", "C*"], cx);

        // Verify setting is disabled by default
        let is_separate_row_enabled = pane.read_with(cx, |_, cx| {
            TabBarSettings::get_global(cx).show_pinned_tabs_in_separate_row
        });
        assert!(
            !is_separate_row_enabled,
            "Separate pinned row should be disabled by default"
        );

        // Verify pinned_tabs_row element does NOT exist (single row layout)
        let pinned_row_bounds = cx.debug_bounds("pinned_tabs_row");
        assert!(
            pinned_row_bounds.is_none(),
            "pinned_tabs_row should not exist when setting is disabled"
        );
    }

    #[gpui::test]
    async fn test_separate_pinned_row_two_rows_when_both_tab_types_exist(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Enable separate row setting
        set_pinned_tabs_separate_row(cx, true);

        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);

        // Pin one tab - now we have both pinned and unpinned tabs
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B", "C*"], cx);

        // Verify pinned_tabs_row element exists (two row layout)
        let pinned_row_bounds = cx.debug_bounds("pinned_tabs_row");
        assert!(
            pinned_row_bounds.is_some(),
            "pinned_tabs_row should exist when setting is enabled and both tab types exist"
        );
    }

    #[gpui::test]
    async fn test_separate_pinned_row_single_row_when_only_pinned_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Enable separate row setting
        set_pinned_tabs_separate_row(cx, true);

        let item_a = add_labeled_item(&pane, "A", false, cx);
        let item_b = add_labeled_item(&pane, "B", false, cx);

        // Pin all tabs - only pinned tabs exist
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B*!"], cx);

        // Verify pinned_tabs_row does NOT exist (single row layout for pinned-only)
        let pinned_row_bounds = cx.debug_bounds("pinned_tabs_row");
        assert!(
            pinned_row_bounds.is_none(),
            "pinned_tabs_row should not exist when only pinned tabs exist (uses single row)"
        );
    }

    #[gpui::test]
    async fn test_separate_pinned_row_single_row_when_only_unpinned_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Enable separate row setting
        set_pinned_tabs_separate_row(cx, true);

        // Add only unpinned tabs
        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        // Verify pinned_tabs_row does NOT exist (single row layout for unpinned-only)
        let pinned_row_bounds = cx.debug_bounds("pinned_tabs_row");
        assert!(
            pinned_row_bounds.is_none(),
            "pinned_tabs_row should not exist when only unpinned tabs exist (uses single row)"
        );
    }

    #[gpui::test]
    async fn test_separate_pinned_row_toggles_between_layouts(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);

        // Pin one tab
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });

        // Initially disabled - single row
        let pinned_row_bounds = cx.debug_bounds("pinned_tabs_row");
        assert!(
            pinned_row_bounds.is_none(),
            "Should be single row when disabled"
        );

        // Enable - two rows
        set_pinned_tabs_separate_row(cx, true);
        cx.run_until_parked();
        let pinned_row_bounds = cx.debug_bounds("pinned_tabs_row");
        assert!(
            pinned_row_bounds.is_some(),
            "Should be two rows when enabled"
        );

        // Disable again - back to single row
        set_pinned_tabs_separate_row(cx, false);
        cx.run_until_parked();
        let pinned_row_bounds = cx.debug_bounds("pinned_tabs_row");
        assert!(
            pinned_row_bounds.is_none(),
            "Should be single row when disabled again"
        );
    }

    #[gpui::test]
    async fn test_separate_pinned_row_has_right_border(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Enable separate row setting
        set_pinned_tabs_separate_row(cx, true);

        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);

        // Pin one tab - now we have both pinned and unpinned tabs (two-row layout)
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B", "C*"], cx);
        cx.run_until_parked();

        // Verify two-row layout is active
        let pinned_row_bounds = cx.debug_bounds("pinned_tabs_row");
        assert!(
            pinned_row_bounds.is_some(),
            "Two-row layout should be active when both pinned and unpinned tabs exist"
        );

        // Verify pinned_tabs_border element exists (the right border after pinned tabs)
        let border_bounds = cx.debug_bounds("pinned_tabs_border");
        assert!(
            border_bounds.is_some(),
            "pinned_tabs_border should exist in two-row layout to show right border"
        );
    }

    #[gpui::test]
    async fn test_pinning_active_tab_without_position_change_maintains_focus(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A
        let item_a = add_labeled_item(&pane, "A", false, cx);
        assert_item_labels(&pane, ["A*"], cx);

        // Add B
        add_labeled_item(&pane, "B", false, cx);
        assert_item_labels(&pane, ["A", "B*"], cx);

        // Activate A again
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.activate_item(ix, true, true, window, cx);
        });
        assert_item_labels(&pane, ["A*", "B"], cx);

        // Pin A - remains active
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A*!", "B"], cx);

        // Unpin A - remain active
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.unpin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A*", "B"], cx);
    }

    #[gpui::test]
    async fn test_pinning_active_tab_with_position_change_maintains_focus(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B, C
        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        let item_c = add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        // Pin C - moves to pinned area, remains active
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["C*!", "A", "B"], cx);

        // Unpin C - moves after pinned area, remains active
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.unpin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["C*", "A", "B"], cx);
    }

    #[gpui::test]
    async fn test_pinning_inactive_tab_without_position_change_preserves_existing_focus(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B
        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        assert_item_labels(&pane, ["A", "B*"], cx);

        // Pin A - already in pinned area, B remains active
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B*"], cx);

        // Unpin A - stays in place, B remains active
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.unpin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A", "B*"], cx);
    }

    #[gpui::test]
    async fn test_pinning_inactive_tab_with_position_change_preserves_existing_focus(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B, C
        add_labeled_item(&pane, "A", false, cx);
        let item_b = add_labeled_item(&pane, "B", false, cx);
        let item_c = add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        // Activate B
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.activate_item(ix, true, true, window, cx);
        });
        assert_item_labels(&pane, ["A", "B*", "C"], cx);

        // Pin C - moves to pinned area, B remains active
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["C!", "A", "B*"], cx);

        // Unpin C - moves after pinned area, B remains active
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.unpin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["C", "A", "B*"], cx);
    }

    #[gpui::test]
    async fn test_dropped_tab_carries_the_project_path_at_drop_time(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_label("A")
                .with_project_items(&[TestProjectItem::new(1, "a.txt", cx)])
        });
        let drop_target = cx.new(CustomDropHandlingItem::new);
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(item.clone()),
                false,
                false,
                None,
                window,
                cx,
            );
            Pane::add_item(
                &pane,
                Box::new(drop_target.clone()),
                true,
                true,
                None,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let tab_bounds = cx
            .debug_bounds("TAB-0")
            .expect("the first tab should be rendered");
        let drop_position = cx.update(|window, _| {
            let size = window.viewport_size();
            gpui::point(size.width / 2., size.height / 2.)
        });

        cx.simulate_event(MouseDownEvent {
            position: tab_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.run_until_parked();

        let moved_project_item = cx.update(|_, cx| TestProjectItem::new(2, "b.txt", cx));
        let moved_project_path =
            moved_project_item.read_with(cx, |project_item, _| project_item.project_path.clone());
        item.update(cx, |item, _| item.project_items = vec![moved_project_item]);

        cx.simulate_event(MouseMoveEvent {
            position: drop_position,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        cx.run_until_parked();
        cx.simulate_event(MouseUpEvent {
            position: drop_position,
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        cx.run_until_parked();

        drop_target.read_with(cx, |drop_target, _| {
            assert_eq!(
                *drop_target.dropped_project_paths.borrow(),
                vec![moved_project_path],
                "the dropped tab should carry the item's project path at drop time"
            );
        });
    }

    #[gpui::test]
    async fn test_handle_tab_drop_respects_is_pane_target(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let source_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&source_pane, "A", false, cx);
        let item_b = add_labeled_item(&source_pane, "B", false, cx);

        let target_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(source_pane.clone(), SplitDirection::Right, window, cx)
        });

        let custom_item = cx.update(|window, cx| {
            let custom_item = Box::new(cx.new(CustomDropHandlingItem::new));
            Pane::add_item(
                &target_pane,
                custom_item.clone(),
                true,
                true,
                None,
                window,
                cx,
            );
            custom_item
        });

        let moved_item_id = item_a.item_id();
        let other_item_id = item_b.item_id();
        let custom_item_id = custom_item.item_id();

        let pane_item_ids = |pane: &Entity<Pane>, cx: &mut VisualTestContext| {
            pane.read_with(cx, |pane, _| {
                pane.items().map(|item| item.item_id()).collect::<Vec<_>>()
            })
        };

        let source_before_item_ids = pane_item_ids(&source_pane, cx);
        assert_eq!(source_before_item_ids, vec![moved_item_id, other_item_id]);

        let target_before_item_ids = pane_item_ids(&target_pane, cx);
        assert_eq!(target_before_item_ids, vec![custom_item_id]);

        let dragged_tab = DraggedTab {
            pane: source_pane.clone(),
            item: item_a.boxed_clone(),
            ix: 0,
            detail: 0,
            is_active: true,
            project_path: None,
        };

        // Dropping item_a onto the target pane itself means the
        // custom item handles the drop and no tab move should occur
        target_pane.update_in(cx, |pane, window, cx| {
            pane.handle_tab_drop(&dragged_tab, pane.active_item_index(), true, window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            custom_item.read_with(cx, |item, _| item.drop_call_count()),
            1
        );
        assert_eq!(pane_item_ids(&source_pane, cx), source_before_item_ids);
        assert_eq!(pane_item_ids(&target_pane, cx), target_before_item_ids);

        // Dropping item_a onto the tab target means the custom handler
        // should be skipped and the pane's default tab drop behavior should run.
        target_pane.update_in(cx, |pane, window, cx| {
            pane.handle_tab_drop(&dragged_tab, pane.active_item_index(), false, window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            custom_item.read_with(cx, |item, _| item.drop_call_count()),
            1
        );
        assert_eq!(pane_item_ids(&source_pane, cx), vec![other_item_id]);

        let target_item_ids = pane_item_ids(&target_pane, cx);
        assert_eq!(target_item_ids, vec![moved_item_id, custom_item_id]);
    }

    #[gpui::test]
    async fn test_drag_unpinned_tab_to_split_creates_pane_with_unpinned_tab(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B. Pin B. Activate A
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        let item_b = add_labeled_item(&pane_a, "B", false, cx);

        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.activate_item(ix, true, true, window, cx);
        });

        // Drag A to create new split
        pane_a.update_in(cx, |pane, window, cx| {
            pane.drag_split_direction = Some(SplitDirection::Right);

            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, true, window, cx);
        });

        // A should be moved to new pane. B should remain pinned, A should not be pinned
        let (pane_a, pane_b) = workspace.read_with(cx, |workspace, _| {
            let panes = workspace.panes();
            (panes[0].clone(), panes[1].clone())
        });
        assert_item_labels(&pane_a, ["B*!"], cx);
        assert_item_labels(&pane_b, ["A*"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_to_split_creates_pane_with_pinned_tab(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B. Pin both. Activate A
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        let item_b = add_labeled_item(&pane_a, "B", false, cx);

        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.activate_item(ix, true, true, window, cx);
        });
        assert_item_labels(&pane_a, ["A*!", "B!"], cx);

        // Drag A to create new split
        pane_a.update_in(cx, |pane, window, cx| {
            pane.drag_split_direction = Some(SplitDirection::Right);

            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, true, window, cx);
        });

        // A should be moved to new pane. Both A and B should still be pinned
        let (pane_a, pane_b) = workspace.read_with(cx, |workspace, _| {
            let panes = workspace.panes();
            (panes[0].clone(), panes[1].clone())
        });
        assert_item_labels(&pane_a, ["B*!"], cx);
        assert_item_labels(&pane_b, ["A*!"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_into_existing_panes_pinned_region(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A to pane A and pin
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A*!"], cx);

        // Add B to pane B and pin
        let pane_b = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane_a.clone(), SplitDirection::Right, window, cx)
        });
        let item_b = add_labeled_item(&pane_b, "B", false, cx);
        pane_b.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_b, ["B*!"], cx);

        // Move A from pane A to pane B's pinned region
        pane_b.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, false, window, cx);
        });

        // A should stay pinned
        assert_item_labels(&pane_a, [], cx);
        assert_item_labels(&pane_b, ["A*!", "B!"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_into_existing_panes_unpinned_region(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A to pane A and pin
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A*!"], cx);

        // Create pane B with pinned item B
        let pane_b = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane_a.clone(), SplitDirection::Right, window, cx)
        });
        let item_b = add_labeled_item(&pane_b, "B", false, cx);
        assert_item_labels(&pane_b, ["B*"], cx);

        pane_b.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_b, ["B*!"], cx);

        // Move A from pane A to pane B's unpinned region
        pane_b.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 1, false, window, cx);
        });

        // A should become pinned
        assert_item_labels(&pane_a, [], cx);
        assert_item_labels(&pane_b, ["B!", "A*"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_into_existing_panes_first_position_with_no_pinned_tabs(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A to pane A and pin
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A*!"], cx);

        // Add B to pane B
        let pane_b = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane_a.clone(), SplitDirection::Right, window, cx)
        });
        add_labeled_item(&pane_b, "B", false, cx);
        assert_item_labels(&pane_b, ["B*"], cx);

        // Move A from pane A to position 0 in pane B, indicating it should stay pinned
        pane_b.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, false, window, cx);
        });

        // A should stay pinned
        assert_item_labels(&pane_a, [], cx);
        assert_item_labels(&pane_b, ["A*!", "B"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_into_existing_pane_at_max_capacity_closes_unpinned_tabs(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        set_max_tabs(cx, Some(2));

        // Add A, B to pane A. Pin both
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        let item_b = add_labeled_item(&pane_a, "B", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A!", "B*!"], cx);

        // Add C, D to pane B. Pin both
        let pane_b = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane_a.clone(), SplitDirection::Right, window, cx)
        });
        let item_c = add_labeled_item(&pane_b, "C", false, cx);
        let item_d = add_labeled_item(&pane_b, "D", false, cx);
        pane_b.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_d.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_b, ["C!", "D*!"], cx);

        // Add a third unpinned item to pane B (exceeds max tabs), but is allowed,
        // as we allow 1 tab over max if the others are pinned or dirty
        add_labeled_item(&pane_b, "E", false, cx);
        assert_item_labels(&pane_b, ["C!", "D!", "E*"], cx);

        // Drag pinned A from pane A to position 0 in pane B
        pane_b.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, false, window, cx);
        });

        // E (unpinned) should be closed, leaving 3 pinned items
        assert_item_labels(&pane_a, ["B*!"], cx);
        assert_item_labels(&pane_b, ["A*!", "C!", "D!"], cx);
    }

    #[gpui::test]
    async fn test_drag_last_pinned_tab_to_same_position_stays_pinned(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A to pane A and pin it
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A*!"], cx);

        // Drag pinned A to position 1 (directly to the right) in the same pane
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 1, false, window, cx);
        });

        // A should still be pinned and active
        assert_item_labels(&pane_a, ["A*!"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_beyond_last_pinned_tab_in_same_pane_stays_pinned(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B to pane A and pin both
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        let item_b = add_labeled_item(&pane_a, "B", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A!", "B*!"], cx);

        // Drag pinned A right of B in the same pane
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 2, false, window, cx);
        });

        // A stays pinned
        assert_item_labels(&pane_a, ["B!", "A*!"], cx);
    }

    #[gpui::test]
    async fn test_dragging_pinned_tab_onto_unpinned_tab_reduces_unpinned_tab_count(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B to pane A and pin A
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        add_labeled_item(&pane_a, "B", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A!", "B*"], cx);

        // Drag pinned A on top of B in the same pane, which changes tab order to B, A
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 1, false, window, cx);
        });

        // Neither are pinned
        assert_item_labels(&pane_a, ["B", "A*"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_beyond_unpinned_tab_in_same_pane_becomes_unpinned(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B to pane A and pin A
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        add_labeled_item(&pane_a, "B", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A!", "B*"], cx);

        // Drag pinned A right of B in the same pane
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 2, false, window, cx);
        });

        // A becomes unpinned
        assert_item_labels(&pane_a, ["B", "A*"], cx);
    }

    #[gpui::test]
    async fn test_drag_unpinned_tab_in_front_of_pinned_tab_in_same_pane_becomes_pinned(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B to pane A and pin A
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        let item_b = add_labeled_item(&pane_a, "B", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A!", "B*"], cx);

        // Drag pinned B left of A in the same pane
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_b.boxed_clone(),
                ix: 1,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, false, window, cx);
        });

        // A becomes unpinned
        assert_item_labels(&pane_a, ["B*!", "A!"], cx);
    }

    #[gpui::test]
    async fn test_drag_unpinned_tab_to_the_pinned_region_stays_pinned(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B, C to pane A and pin A
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        add_labeled_item(&pane_a, "B", false, cx);
        let item_c = add_labeled_item(&pane_a, "C", false, cx);
        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A!", "B", "C*"], cx);

        // Drag pinned C left of B in the same pane
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_c.boxed_clone(),
                ix: 2,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 1, false, window, cx);
        });

        // A stays pinned, B and C remain unpinned
        assert_item_labels(&pane_a, ["A!", "C*", "B"], cx);
    }

    #[gpui::test]
    async fn test_drag_unpinned_tab_into_existing_panes_pinned_region(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add unpinned item A to pane A
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        assert_item_labels(&pane_a, ["A*"], cx);

        // Create pane B with pinned item B
        let pane_b = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane_a.clone(), SplitDirection::Right, window, cx)
        });
        let item_b = add_labeled_item(&pane_b, "B", false, cx);
        pane_b.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_b, ["B*!"], cx);

        // Move A from pane A to pane B's pinned region
        pane_b.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, false, window, cx);
        });

        // A should become pinned since it was dropped in the pinned region
        assert_item_labels(&pane_a, [], cx);
        assert_item_labels(&pane_b, ["A*!", "B!"], cx);
    }

    #[gpui::test]
    async fn test_drag_unpinned_tab_into_existing_panes_unpinned_region(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add unpinned item A to pane A
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        assert_item_labels(&pane_a, ["A*"], cx);

        // Create pane B with one pinned item B
        let pane_b = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane_a.clone(), SplitDirection::Right, window, cx)
        });
        let item_b = add_labeled_item(&pane_b, "B", false, cx);
        pane_b.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_b, ["B*!"], cx);

        // Move A from pane A to pane B's unpinned region
        pane_b.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 1, true, window, cx);
        });

        // A should remain unpinned since it was dropped outside the pinned region
        assert_item_labels(&pane_a, [], cx);
        assert_item_labels(&pane_b, ["B!", "A*"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_throughout_entire_range_of_pinned_tabs_both_directions(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B, C and pin all
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        let item_b = add_labeled_item(&pane_a, "B", false, cx);
        let item_c = add_labeled_item(&pane_a, "C", false, cx);
        assert_item_labels(&pane_a, ["A", "B", "C*"], cx);

        pane_a.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);

            let ix = pane.index_for_item_id(item_c.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane_a, ["A!", "B!", "C*!"], cx);

        // Move A to right of B
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 1, false, window, cx);
        });

        // A should be after B and all are pinned
        assert_item_labels(&pane_a, ["B!", "A*!", "C!"], cx);

        // Move A to right of C
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 1,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 2, false, window, cx);
        });

        // A should be after C and all are pinned
        assert_item_labels(&pane_a, ["B!", "C!", "A*!"], cx);

        // Move A to left of C
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 2,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 1, false, window, cx);
        });

        // A should be before C and all are pinned
        assert_item_labels(&pane_a, ["B!", "A*!", "C!"], cx);

        // Move A to left of B
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 1,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, false, window, cx);
        });

        // A should be before B and all are pinned
        assert_item_labels(&pane_a, ["A*!", "B!", "C!"], cx);
    }

    #[gpui::test]
    async fn test_drag_first_tab_to_last_position(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B, C
        let item_a = add_labeled_item(&pane_a, "A", false, cx);
        add_labeled_item(&pane_a, "B", false, cx);
        add_labeled_item(&pane_a, "C", false, cx);
        assert_item_labels(&pane_a, ["A", "B", "C*"], cx);

        // Move A to the end
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_a.boxed_clone(),
                ix: 0,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 2, false, window, cx);
        });

        // A should be at the end
        assert_item_labels(&pane_a, ["B", "C", "A*"], cx);
    }

    #[gpui::test]
    async fn test_drag_last_tab_to_first_position(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane_a = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add A, B, C
        add_labeled_item(&pane_a, "A", false, cx);
        add_labeled_item(&pane_a, "B", false, cx);
        let item_c = add_labeled_item(&pane_a, "C", false, cx);
        assert_item_labels(&pane_a, ["A", "B", "C*"], cx);

        // Move C to the beginning
        pane_a.update_in(cx, |pane, window, cx| {
            let dragged_tab = DraggedTab {
                pane: pane_a.clone(),
                item: item_c.boxed_clone(),
                ix: 2,
                detail: 0,
                is_active: true,
                project_path: None,
            };
            pane.handle_tab_drop(&dragged_tab, 0, false, window, cx);
        });

        // C should be at the beginning
        assert_item_labels(&pane_a, ["C*", "A", "B"], cx);
    }

    #[gpui::test]
    async fn test_drag_tab_to_middle_tab_with_mouse_events(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        add_labeled_item(&pane, "D", false, cx);
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);
        cx.run_until_parked();

        let tab_a_bounds = cx
            .debug_bounds("TAB-0")
            .expect("Tab A (index 0) should have debug bounds");
        let tab_c_bounds = cx
            .debug_bounds("TAB-2")
            .expect("Tab C (index 2) should have debug bounds");

        cx.simulate_event(MouseDownEvent {
            position: tab_a_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.run_until_parked();
        cx.simulate_event(MouseMoveEvent {
            position: tab_c_bounds.center(),
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        cx.run_until_parked();
        cx.simulate_event(MouseUpEvent {
            position: tab_c_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        cx.run_until_parked();

        assert_item_labels(&pane, ["B", "C", "A*", "D"], cx);
    }

    #[gpui::test]
    async fn test_drag_pinned_tab_when_show_pinned_tabs_in_separate_row_enabled(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        set_pinned_tabs_separate_row(cx, true);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        let item_b = add_labeled_item(&pane, "B", false, cx);
        let item_c = add_labeled_item(&pane, "C", false, cx);
        let item_d = add_labeled_item(&pane, "D", false, cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.pin_tab_at(
                pane.index_for_item_id(item_a.item_id()).unwrap(),
                window,
                cx,
            );
            pane.pin_tab_at(
                pane.index_for_item_id(item_b.item_id()).unwrap(),
                window,
                cx,
            );
            pane.pin_tab_at(
                pane.index_for_item_id(item_c.item_id()).unwrap(),
                window,
                cx,
            );
            pane.pin_tab_at(
                pane.index_for_item_id(item_d.item_id()).unwrap(),
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["A!", "B!", "C!", "D*!"], cx);
        cx.run_until_parked();

        let tab_a_bounds = cx
            .debug_bounds("TAB-0")
            .expect("Tab A (index 0) should have debug bounds");
        let tab_c_bounds = cx
            .debug_bounds("TAB-2")
            .expect("Tab C (index 2) should have debug bounds");

        cx.simulate_event(MouseDownEvent {
            position: tab_a_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.run_until_parked();
        cx.simulate_event(MouseMoveEvent {
            position: tab_c_bounds.center(),
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        cx.run_until_parked();
        cx.simulate_event(MouseUpEvent {
            position: tab_c_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        cx.run_until_parked();

        assert_item_labels(&pane, ["B!", "C!", "A*!", "D!"], cx);
    }

    #[gpui::test]
    async fn test_drag_unpinned_tab_when_show_pinned_tabs_in_separate_row_enabled(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        set_pinned_tabs_separate_row(cx, true);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        add_labeled_item(&pane, "D", false, cx);
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);
        cx.run_until_parked();

        let tab_a_bounds = cx
            .debug_bounds("TAB-0")
            .expect("Tab A (index 0) should have debug bounds");
        let tab_c_bounds = cx
            .debug_bounds("TAB-2")
            .expect("Tab C (index 2) should have debug bounds");

        cx.simulate_event(MouseDownEvent {
            position: tab_a_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.run_until_parked();
        cx.simulate_event(MouseMoveEvent {
            position: tab_c_bounds.center(),
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        cx.run_until_parked();
        cx.simulate_event(MouseUpEvent {
            position: tab_c_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        cx.run_until_parked();

        assert_item_labels(&pane, ["B", "C", "A*", "D"], cx);
    }

    #[gpui::test]
    async fn test_drag_mixed_tabs_when_show_pinned_tabs_in_separate_row_enabled(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        set_pinned_tabs_separate_row(cx, true);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        let item_b = add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        add_labeled_item(&pane, "D", false, cx);
        add_labeled_item(&pane, "E", false, cx);
        add_labeled_item(&pane, "F", false, cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.pin_tab_at(
                pane.index_for_item_id(item_a.item_id()).unwrap(),
                window,
                cx,
            );
            pane.pin_tab_at(
                pane.index_for_item_id(item_b.item_id()).unwrap(),
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["A!", "B!", "C", "D", "E", "F*"], cx);
        cx.run_until_parked();

        let tab_c_bounds = cx
            .debug_bounds("TAB-2")
            .expect("Tab C (index 2) should have debug bounds");
        let tab_e_bounds = cx
            .debug_bounds("TAB-4")
            .expect("Tab E (index 4) should have debug bounds");

        cx.simulate_event(MouseDownEvent {
            position: tab_c_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.run_until_parked();
        cx.simulate_event(MouseMoveEvent {
            position: tab_e_bounds.center(),
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        cx.run_until_parked();
        cx.simulate_event(MouseUpEvent {
            position: tab_e_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        cx.run_until_parked();

        assert_item_labels(&pane, ["A!", "B!", "D", "E", "C*", "F"], cx);
    }

    #[gpui::test]
    async fn test_middle_click_pinned_tab_does_not_close(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.pin_tab_at(
                pane.index_for_item_id(item_a.item_id()).unwrap(),
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["A!", "B*"], cx);
        cx.run_until_parked();

        let tab_a_bounds = cx
            .debug_bounds("TAB-0")
            .expect("Tab A (index 1) should have debug bounds");
        let tab_b_bounds = cx
            .debug_bounds("TAB-1")
            .expect("Tab B (index 2) should have debug bounds");

        cx.simulate_event(MouseDownEvent {
            position: tab_a_bounds.center(),
            button: MouseButton::Middle,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });

        cx.run_until_parked();

        cx.simulate_event(MouseUpEvent {
            position: tab_a_bounds.center(),
            button: MouseButton::Middle,
            modifiers: Modifiers::default(),
            click_count: 1,
        });

        cx.run_until_parked();

        cx.simulate_event(MouseDownEvent {
            position: tab_b_bounds.center(),
            button: MouseButton::Middle,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });

        cx.run_until_parked();

        cx.simulate_event(MouseUpEvent {
            position: tab_b_bounds.center(),
            button: MouseButton::Middle,
            modifiers: Modifiers::default(),
            click_count: 1,
        });

        cx.run_until_parked();

        assert_item_labels(&pane, ["A*!"], cx);
    }

    actions!(pane_test, [DoubleClickTestItem]);

    fn add_item_reading_its_pane_on_tab_double_click(
        workspace: &Entity<Workspace>,
        pane: &Entity<Pane>,
        label: &str,
        action: Option<Box<dyn Action>>,
        cx: &mut VisualTestContext,
    ) -> Box<Entity<TestItem>> {
        let workspace_handle = workspace.downgrade();
        add_item_reading_its_containers(
            pane,
            HookBits::TAB_ACTIONS,
            |item, _| {
                let item = item
                    .with_label(label)
                    .with_workspace_reader(workspace_handle);
                match action {
                    Some(action) => item.with_tab_double_click_action(action),
                    None => item,
                }
            },
            cx,
        )
    }

    fn add_item_reading_its_containers(
        pane: &Entity<Pane>,
        hooks: HookBits,
        build: impl FnOnce(TestItem, &mut Context<TestItem>) -> TestItem,
        cx: &mut VisualTestContext,
    ) -> Box<Entity<TestItem>> {
        let pane_handle = pane.downgrade();
        let item = cx.update(|window, cx| {
            let item =
                Box::new(cx.new(|cx| build(TestItem::new(cx).with_pane_reader(pane_handle), cx)));
            Pane::add_item(pane, item.clone(), false, false, None, window, cx);
            item
        });
        item.read_with(cx, |item, _| item.read_containers_in(hooks));
        item
    }

    fn stop_reading_containers(item: &Entity<TestItem>, cx: &mut VisualTestContext) -> usize {
        item.read_with(cx, |item, _| {
            item.read_containers_in(HookBits::default());
            item.container_reads.get()
        })
    }

    #[gpui::test]
    async fn test_tab_bar_renders_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let item = add_item_reading_its_containers(
            &pane,
            HookBits::TAB_RENDERING,
            |item, _| item.with_label("B").with_dirty(true),
            cx,
        );
        pane.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > 0,
            "rendering the tab bar should run the item's tab hooks"
        );
        item.read_with(cx, |item, _| {
            assert!(
                item.tab_detail.get().is_some(),
                "the tab bar should render the item's tab content"
            );
        });
        assert_item_labels(&pane, ["A", "B*^"], cx);
    }

    #[gpui::test]
    async fn test_tab_context_menu_opens_for_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let item = add_item_reading_its_containers(
            &pane,
            HookBits::TAB_RENDERING | HookBits::PROJECT_ITEMS | HookBits::TAB_ACTIONS,
            |item, cx| {
                item.with_label("B")
                    .with_project_items(&[TestProjectItem::new(1, "B.txt", cx)])
            },
            cx,
        );
        pane.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        let tab_bounds = cx
            .debug_bounds("TAB-1")
            .expect("the tab of B should have debug bounds");
        cx.simulate_event(MouseDownEvent {
            position: tab_bounds.center(),
            button: MouseButton::Right,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.run_until_parked();

        item.read_with(cx, |item, _| {
            assert_eq!(
                item.tab_actions_requests.get(),
                1,
                "the right click should build the tab's context menu once"
            );
        });
        assert!(
            stop_reading_containers(&item, cx) > 0,
            "the tab and its context menu should run the item's hooks"
        );
        assert_item_labels(&pane, ["A", "B*"], cx);
    }

    struct ToolbarItemReadingItsPane {
        pane: WeakEntity<Pane>,
        toolbar: WeakEntity<Toolbar>,
        reads_containers: bool,
        context_reads: Cell<usize>,
        container_reads: usize,
        activations: usize,
        renders: usize,
        active_item_id: Option<EntityId>,
        pane_focused: Option<bool>,
    }

    impl ToolbarItemReadingItsPane {
        fn new(pane: &Entity<Pane>, reads_containers: bool, cx: &App) -> Self {
            Self {
                pane: pane.downgrade(),
                toolbar: pane.read(cx).toolbar().downgrade(),
                reads_containers,
                context_reads: Cell::new(0),
                container_reads: 0,
                activations: 0,
                renders: 0,
                active_item_id: None,
                pane_focused: None,
            }
        }

        fn read_containers(&mut self, cx: &App) {
            if !self.reads_containers {
                return;
            }
            if let Some(pane) = self.pane.upgrade() {
                pane.read(cx);
                self.container_reads += 1;
            }
            if let Some(toolbar) = self.toolbar.upgrade() {
                toolbar.read(cx);
                self.container_reads += 1;
            }
        }
    }

    impl EventEmitter<ToolbarItemEvent> for ToolbarItemReadingItsPane {}

    impl Render for ToolbarItemReadingItsPane {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            div()
        }
    }

    impl ToolbarItemView for ToolbarItemReadingItsPane {
        fn set_active_pane_item(
            &mut self,
            active_pane_item: Option<&dyn ItemHandle>,
            _window: &mut Window,
            cx: &mut Context<Self>,
        ) -> ToolbarItemLocation {
            self.read_containers(cx);
            self.activations += 1;
            self.active_item_id = active_pane_item.map(|item| item.item_id());
            ToolbarItemLocation::PrimaryLeft
        }

        fn pane_focus_update(
            &mut self,
            pane_focused: bool,
            _window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            self.read_containers(cx);
            self.pane_focused = Some(pane_focused);
        }

        fn contribute_context(&self, _context: &mut KeyContext, cx: &App) {
            if let Some(pane) = self.pane.upgrade() {
                pane.read(cx);
                self.context_reads.set(self.context_reads.get() + 1);
            }
        }
    }

    #[gpui::test]
    async fn test_pane_key_context_comes_from_toolbar_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let toolbar_item = add_toolbar_item_reading_its_pane(&pane, cx);
        pane.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        toolbar_item.read_with(cx, |toolbar_item, _| {
            assert!(
                toolbar_item.context_reads.get() > 0,
                "rendering the pane should ask the toolbar item for its key context"
            );
        });
        assert_item_labels(&pane, ["A*"], cx);
    }

    fn add_toolbar_item_reading_its_pane(
        pane: &Entity<Pane>,
        cx: &mut VisualTestContext,
    ) -> Entity<ToolbarItemReadingItsPane> {
        let toolbar_item = cx.new(|cx| ToolbarItemReadingItsPane::new(pane, false, cx));
        let toolbar = pane.read_with(cx, |pane, _| pane.toolbar().clone());
        toolbar.update_in(cx, |toolbar, window, cx| {
            toolbar.add_item(toolbar_item.clone(), window, cx)
        });
        cx.run_until_parked();
        toolbar_item.update(cx, |toolbar_item, _| toolbar_item.reads_containers = true);
        toolbar_item
    }

    fn toolbar_container_reads(
        toolbar_item: &Entity<ToolbarItemReadingItsPane>,
        cx: &mut VisualTestContext,
    ) -> usize {
        toolbar_item.read_with(cx, |toolbar_item, _| toolbar_item.container_reads)
    }

    #[gpui::test]
    async fn test_toolbar_item_added_during_a_pane_update_reads_its_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_labeled_item(&pane, "A", false, cx);
        let toolbar_item = cx.new(|cx| ToolbarItemReadingItsPane::new(&pane, true, cx));
        pane.update_in(cx, |pane, window, cx| {
            pane.toolbar().update(cx, |toolbar, cx| {
                toolbar.add_item(toolbar_item.clone(), window, cx)
            });
        });
        cx.run_until_parked();

        toolbar_item.read_with(cx, |toolbar_item, _| {
            assert!(
                toolbar_item.container_reads > 0,
                "adding the toolbar item should give it the pane's active item"
            );
            assert_eq!(toolbar_item.active_item_id, Some(item.item_id()));
            assert!(
                toolbar_item.renders > 0,
                "the toolbar should show the item at the location it returned"
            );
        });
    }

    #[gpui::test]
    async fn test_adding_an_item_updates_toolbar_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let toolbar_item = add_toolbar_item_reading_its_pane(&pane, cx);
        let reads_before = toolbar_container_reads(&toolbar_item, cx);

        let item = add_labeled_item(&pane, "B", false, cx);
        cx.run_until_parked();

        assert!(
            toolbar_container_reads(&toolbar_item, cx) > reads_before,
            "adding an item should give the toolbar item the new active item"
        );
        toolbar_item.read_with(cx, |toolbar_item, _| {
            assert_eq!(toolbar_item.active_item_id, Some(item.item_id()));
        });
        assert_item_labels(&pane, ["A", "B*"], cx);
    }

    #[gpui::test]
    async fn test_activating_an_item_updates_toolbar_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        let toolbar_item = add_toolbar_item_reading_its_pane(&pane, cx);
        let reads_before = toolbar_container_reads(&toolbar_item, cx);
        let activations_before =
            toolbar_item.read_with(cx, |toolbar_item, _| toolbar_item.activations);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, false, false, window, cx);
            pane.activate_item(1, false, false, window, cx);
            pane.activate_item(0, false, false, window, cx);
        });
        cx.run_until_parked();

        assert!(
            toolbar_container_reads(&toolbar_item, cx) > reads_before,
            "activating an item should give the toolbar item the new active item"
        );
        toolbar_item.read_with(cx, |toolbar_item, _| {
            assert_eq!(
                toolbar_item.activations,
                activations_before + 1,
                "activations within one update should reach the toolbar item once"
            );
            assert_eq!(toolbar_item.active_item_id, Some(item.item_id()));
        });
        assert_item_labels(&pane, ["A*", "B"], cx);
    }

    #[gpui::test]
    async fn test_pane_focus_reaches_toolbar_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let toolbar_item = add_toolbar_item_reading_its_pane(&pane, cx);
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let other_focus_handle = other_pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        cx.run_until_parked();
        let reads_before = toolbar_container_reads(&toolbar_item, cx);

        let focus_handle = pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&focus_handle, cx));
        cx.run_until_parked();
        assert!(
            toolbar_container_reads(&toolbar_item, cx) > reads_before,
            "focusing the pane should notify the toolbar item"
        );
        toolbar_item.read_with(cx, |toolbar_item, _| {
            assert_eq!(toolbar_item.pane_focused, Some(true));
        });

        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        cx.run_until_parked();
        toolbar_item.read_with(cx, |toolbar_item, _| {
            assert_eq!(toolbar_item.pane_focused, Some(false));
        });
    }

    #[gpui::test]
    async fn test_activating_another_item_deactivates_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::DEACTIVATED,
            |item, _| item.with_label("A"),
            cx,
        );
        add_labeled_item(&pane, "B", false, cx);
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > 0,
            "activating another item should deactivate the previous one"
        );
        pane.read_with(cx, |pane, _| assert!(pane.can_navigate_backward()));
        assert_item_labels(&pane, ["A", "B*"], cx);
    }

    #[gpui::test]
    async fn test_removing_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::DEACTIVATED | HookBits::ON_REMOVED | HookBits::ACTIVE_PROJECT_PATH,
            |item, cx| {
                item.with_label("A")
                    .with_project_items(&[TestProjectItem::new(1, "A.txt", cx)])
            },
            cx,
        );
        add_labeled_item(&pane, "B", false, cx);
        cx.run_until_parked();
        let reads_before = item.read_with(cx, |item, _| item.container_reads.get());

        let item_id = item.entity_id();
        pane.update_in(cx, |pane, window, cx| {
            pane.remove_item(item_id, false, true, window, cx);
        });
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > reads_before,
            "removing the item should deactivate it and record its path"
        );
        pane.read_with(cx, |pane, _| {
            assert!(pane.nav_history().path_for_item(item_id).is_some());
        });
        assert_item_labels(&pane, ["B*"], cx);
    }

    #[gpui::test]
    async fn test_toggling_read_only_on_tabs_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::TOGGLE_READ_ONLY,
            |item, _| item.with_label("A"),
            cx,
        );
        let pane_handle = pane.downgrade();
        cx.update(|window, cx| Pane::toggle_item_read_only(&pane_handle, 0, window, cx));
        cx.run_until_parked();

        assert!(stop_reading_containers(&item, cx) > 0);
        item.read_with(cx, |item, _| {
            assert_eq!(item.capability, Capability::Read);
        });
    }

    #[gpui::test]
    async fn test_dropping_a_cloned_tab_clones_items_that_read_their_workspace(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let workspace_handle = workspace.downgrade();
        let item = add_item_reading_its_containers(
            &pane,
            HookBits::CLONE_ON_SPLIT,
            |item, _| item.with_label("A").with_workspace_reader(workspace_handle),
            cx,
        );
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        cx.simulate_modifiers_change(if cfg!(target_os = "macos") {
            Modifiers::alt()
        } else {
            Modifiers::control()
        });
        let dragged_tab = DraggedTab {
            pane: pane.clone(),
            item: item.boxed_clone(),
            ix: 0,
            detail: 0,
            is_active: true,
            project_path: None,
        };
        other_pane.update_in(cx, |other_pane, window, cx| {
            other_pane.handle_tab_drop(&dragged_tab, 0, false, window, cx);
        });
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > 0,
            "dropping the tab with the clone modifier should clone the item"
        );
        other_pane.read_with(cx, |pane, _| assert_eq!(pane.items_len(), 1));
        assert_item_labels(&pane, ["A*"], cx);
    }

    fn new_item_reading_its_containers(
        pane: &Entity<Pane>,
        hooks: HookBits,
        build: impl FnOnce(TestItem, &mut Context<TestItem>) -> TestItem,
        cx: &mut VisualTestContext,
    ) -> Box<Entity<TestItem>> {
        let pane_handle = pane.downgrade();
        let item =
            Box::new(cx.new(|cx| build(TestItem::new(cx).with_pane_reader(pane_handle), cx)));
        item.read_with(cx, |item, _| item.read_containers_in(hooks));
        item
    }

    fn item_is_focused(item: &Entity<TestItem>, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| item.read(cx).focus_handle(cx).is_focused(window))
    }

    fn test_item_builder(label: &'static str) -> WorkspaceItemBuilder {
        Box::new(
            move |_: &mut Pane, _: &mut Window, cx: &mut Context<Pane>| -> Box<dyn ItemHandle> {
                Box::new(cx.new(|cx| TestItem::new(cx).with_label(label)))
            },
        )
    }

    #[gpui::test]
    async fn test_add_item_dedups_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let hooks = HookBits::BUFFER_KIND | HookBits::PROJECT_ITEMS | HookBits::FOCUS_HANDLE;
        let workspace_handle = workspace.downgrade();
        let existing = add_item_reading_its_containers(
            &pane,
            hooks,
            |item, cx| {
                item.with_label("A")
                    .with_workspace_reader(workspace_handle.clone())
                    .with_project_items(&[TestProjectItem::new(1, "A.txt", cx)])
            },
            cx,
        );
        let duplicate = new_item_reading_its_containers(
            &pane,
            hooks,
            |item, cx| {
                item.with_label("A2")
                    .with_workspace_reader(workspace_handle)
                    .with_project_items(&[TestProjectItem::new(1, "A.txt", cx)])
            },
            cx,
        );
        cx.update(|window, cx| {
            Pane::add_item(&pane, duplicate.clone(), true, true, None, window, cx)
        });
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&existing, cx) > 0,
            "adding a duplicate should compare it with the existing item and focus that"
        );
        assert!(
            stop_reading_containers(&duplicate, cx) > 0,
            "adding an item should read its project entries"
        );
        assert!(item_is_focused(&existing, cx));
        assert_item_labels(&pane, ["A*"], cx);
    }

    #[gpui::test]
    async fn test_add_item_over_max_tabs_closes_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_max_tabs(cx, Some(2));
        let dirty = add_item_reading_its_containers(
            &pane,
            HookBits::IS_DIRTY,
            |item, _| item.with_label("A").with_dirty(true),
            cx,
        );
        let clean = add_item_reading_its_containers(
            &pane,
            HookBits::IS_DIRTY,
            |item, _| item.with_label("B"),
            cx,
        );
        add_labeled_item(&pane, "C", false, cx);
        cx.run_until_parked();

        assert!(stop_reading_containers(&dirty, cx) > 0);
        assert!(
            stop_reading_containers(&clean, cx) > 0,
            "reaching the tab limit should ask the items whether they are dirty"
        );
        assert_item_labels(&pane, ["A^", "C*"], cx);
    }

    #[gpui::test]
    async fn test_settings_changed_lowering_max_tabs_closes_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let dirty = add_item_reading_its_containers(
            &pane,
            HookBits::IS_DIRTY,
            |item, _| item.with_label("A").with_dirty(true),
            cx,
        );
        let clean = add_item_reading_its_containers(
            &pane,
            HookBits::IS_DIRTY,
            |item, _| item.with_label("B"),
            cx,
        );
        add_labeled_item(&pane, "Settings", false, cx);

        set_max_tabs(cx, Some(1));
        cx.run_until_parked();

        assert!(stop_reading_containers(&dirty, cx) > 0);
        assert!(
            stop_reading_containers(&clean, cx) > 0,
            "lowering the tab limit should ask the items whether they are dirty"
        );
        assert_item_labels(&pane, ["A^", "Settings*"], cx);
    }

    #[gpui::test]
    async fn test_open_item_finds_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let project_item = cx.update(|_, cx| TestProjectItem::new(1, "A.txt", cx));
        let project_path = project_item
            .read_with(cx, |project_item, _| project_item.project_path.clone())
            .unwrap();
        let workspace_handle = workspace.downgrade();
        let existing = add_item_reading_its_containers(
            &pane,
            HookBits::BUFFER_KIND | HookBits::PROJECT_ITEMS | HookBits::ACTIVE_PROJECT_PATH,
            |item, _| {
                item.with_label("A")
                    .with_workspace_reader(workspace_handle)
                    .with_project_items(std::slice::from_ref(&project_item))
            },
            cx,
        );

        let opened_by_entry = cx.update(|window, cx| {
            Pane::open_item(
                &pane,
                Some(ProjectEntryId::from_proto(1)),
                project_path.clone(),
                true,
                false,
                true,
                None,
                window,
                cx,
                test_item_builder("unused"),
            )
        });
        let opened_by_path = cx.update(|window, cx| {
            Pane::open_item(
                &pane,
                None,
                project_path.clone(),
                true,
                false,
                true,
                None,
                window,
                cx,
                test_item_builder("unused"),
            )
        });
        let other_project_item = cx.update(|_, cx| TestProjectItem::new(2, "B.txt", cx));
        let other_project_path = other_project_item
            .read_with(cx, |project_item, _| project_item.project_path.clone())
            .unwrap();
        let opened_new = cx.update(|window, cx| {
            Pane::open_item(
                &pane,
                Some(ProjectEntryId::from_proto(2)),
                other_project_path,
                true,
                false,
                true,
                None,
                window,
                cx,
                test_item_builder("B"),
            )
        });
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&existing, cx) > 0,
            "opening an item should compare it with the open items"
        );
        assert_eq!(opened_by_entry.item_id(), existing.item_id());
        assert_eq!(opened_by_path.item_id(), existing.item_id());
        assert_ne!(opened_new.item_id(), existing.item_id());
        assert_item_labels(&pane, ["A", "B*"], cx);
    }

    #[gpui::test]
    async fn test_handle_item_edit_unpreviews_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update_global::<SettingsStore, ()>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.preview_tabs.get_or_insert_default().enabled = Some(true);
            });
        });
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::PRESERVE_PREVIEW,
            |item, _| item.with_label("A"),
            cx,
        );
        cx.run_until_parked();
        let item_id = item.item_id();
        pane.update(cx, |pane, cx| pane.set_preview_item_id(Some(item_id), cx));

        item.update(cx, |_, cx| cx.emit(ItemEvent::Edit));
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > 0,
            "editing the preview item should ask it whether to stay a preview"
        );
        pane.read_with(cx, |pane, _| assert_eq!(pane.preview_item_id(), None));
    }

    #[gpui::test]
    async fn test_handle_deleted_project_item_removes_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::BUFFER_KIND | HookBits::PROJECT_ITEMS,
            |item, cx| {
                item.with_label("A")
                    .with_project_items(&[TestProjectItem::new(1, "A.txt", cx)])
            },
            cx,
        );
        add_labeled_item(&pane, "B", false, cx);

        let removed = cx.update(|window, cx| {
            Pane::handle_deleted_project_item(&pane, ProjectEntryId::from_proto(1), window, cx)
        });
        cx.run_until_parked();

        assert_eq!(removed, Some(()));
        assert!(stop_reading_containers(&item, cx) > 0);
        assert_item_labels(&pane, ["B*"], cx);
    }

    #[gpui::test]
    async fn test_focus_in_focuses_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, _| item.with_label("A"),
            cx,
        );
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let other_focus_handle = other_pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        cx.run_until_parked();
        let reads_before = item.read_with(cx, |item, _| item.container_reads.get());

        let focus_handle = pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&focus_handle, cx));
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > reads_before,
            "focusing the pane should move focus into its active item"
        );
        assert!(item_is_focused(&item, cx));
    }

    #[gpui::test]
    async fn test_activate_item_focuses_the_last_requested_item_that_reads_its_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let first = add_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, _| item.with_label("A"),
            cx,
        );
        let second = add_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, _| item.with_label("B"),
            cx,
        );
        let has_focus = pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, true, true, window, cx);
            pane.activate_item(1, true, true, window, cx);
            pane.has_focus(window, cx)
        });
        cx.run_until_parked();

        assert!(
            has_focus,
            "the pane should hold focus until its item takes it"
        );
        assert!(stop_reading_containers(&second, cx) > 0);
        stop_reading_containers(&first, cx);
        assert!(item_is_focused(&second, cx));
        assert!(!item_is_focused(&first, cx));

        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let other_focus_handle = other_pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, true, true, window, cx);
            window.focus(&other_focus_handle, cx);
        });
        cx.run_until_parked();

        assert!(
            cx.update(|window, _| other_focus_handle.is_focused(window)),
            "a later focus change in the same update should win"
        );
        assert!(!item_is_focused(&first, cx));
        assert_item_labels(&pane, ["A*", "B"], cx);
    }

    #[gpui::test]
    async fn test_add_item_keeps_pane_focus_for_items_that_read_their_pane_before_rendering(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let focus_handle = pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&focus_handle, cx));
        cx.run_until_parked();

        let item = new_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, _| item.with_label("B"),
            cx,
        );
        cx.update(|window, cx| Pane::add_item(&pane, item.clone(), true, true, None, window, cx));
        let has_focus = cx.update(|window, cx| pane.read(cx).has_focus(window, cx));

        assert!(stop_reading_containers(&item, cx) > 0);
        assert!(
            has_focus,
            "the pane should count focus on its new active item"
        );
        assert!(item_is_focused(&item, cx));
        assert_item_labels(&pane, ["A", "B*"], cx);
    }

    fn has_focus_and_item_focus_check(
        pane: &Entity<Pane>,
        item: &Entity<TestItem>,
        cx: &mut VisualTestContext,
    ) -> (bool, bool) {
        cx.update(|window, cx| {
            let pane = pane.read(cx);
            assert_eq!(
                pane.active_item().map(|active_item| active_item.item_id()),
                Some(item.entity_id())
            );
            let item_check = pane.focus_handle.contains_focused(window, cx)
                || item.read(cx).focus_handle(cx).contains_focused(window, cx);
            (pane.has_focus(window, cx), item_check)
        })
    }

    #[gpui::test]
    async fn test_has_focus_when_items_that_read_their_pane_focus_their_child(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let other_focus_handle = other_pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        cx.run_until_parked();

        let item = new_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, cx| item.with_label("B").with_child_focus_handles(1, cx),
            cx,
        );
        let child_focus_handle = item.read_with(cx, |item, _| item.child_focus_handles[0].clone());
        cx.update(|window, cx| {
            Pane::add_item(&pane, item.clone(), false, false, None, window, cx);
            window.focus(&child_focus_handle, cx);
        });
        assert!(
            stop_reading_containers(&item, cx) > 0,
            "adding the item should read its focus handle"
        );
        let (has_focus, item_check) = has_focus_and_item_focus_check(&pane, &item, cx);
        assert_eq!(
            has_focus, item_check,
            "before rendering, has_focus should match the item focus handle check"
        );

        cx.run_until_parked();
        let (has_focus, item_check) = has_focus_and_item_focus_check(&pane, &item, cx);
        assert!(
            item_check,
            "the rendered item should contain its focused child"
        );
        assert_eq!(has_focus, item_check);
    }

    #[gpui::test]
    async fn test_has_focus_when_focus_enters_items_that_read_their_pane_directly(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let other_focus_handle = other_pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        cx.run_until_parked();

        let item = new_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, _| item.with_label("B"),
            cx,
        );
        cx.update(|window, cx| {
            Pane::add_item(&pane, item.clone(), false, false, None, window, cx);
            let focus_handle = item.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
        });
        assert!(
            stop_reading_containers(&item, cx) > 0,
            "adding the item should read its focus handle"
        );
        let (has_focus, item_check) = has_focus_and_item_focus_check(&pane, &item, cx);
        assert!(
            item_check,
            "the item focus handle should contain itself before rendering"
        );
        assert_eq!(has_focus, item_check);

        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        cx.run_until_parked();
        let (has_focus, item_check) = has_focus_and_item_focus_check(&pane, &item, cx);
        assert!(!item_check);
        assert_eq!(has_focus, item_check);

        cx.update(|window, cx| {
            let focus_handle = item.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
        });
        cx.run_until_parked();
        let (has_focus, item_check) = has_focus_and_item_focus_check(&pane, &item, cx);
        assert!(
            item_check,
            "focusing the rendered item should count as pane focus"
        );
        assert_eq!(has_focus, item_check);
    }

    #[gpui::test]
    async fn test_pane_render_refreshes_swapped_focus_handles_of_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let other_focus_handle = other_pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        cx.run_until_parked();

        let item = cx.new(|cx| SwappingFocusItem::new(pane.downgrade(), cx));
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(item.clone()),
                false,
                false,
                None,
                window,
                cx,
            )
        });
        item.update(cx, |item, _| item.reads_pane = true);
        cx.run_until_parked();

        let unrendered_focus_handle = item.update(cx, |item, _| {
            item.swapped = true;
            item.unrendered_focus_handle.clone()
        });
        pane.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        let reads_after_render = item.read_with(cx, |item, _| item.pane_reads.get());

        let (has_focus, item_check) = cx.update(|window, cx| {
            window.focus(&unrendered_focus_handle, cx);
            let pane = pane.read(cx);
            let item_check = pane.focus_handle.contains_focused(window, cx)
                || item.read(cx).focus_handle(cx).contains_focused(window, cx);
            (pane.has_focus(window, cx), item_check)
        });

        assert!(
            reads_after_render > 0,
            "rendering the pane should ask the item for its focus handle"
        );
        assert!(
            item_check,
            "the item's current focus handle is the focused one"
        );
        assert_eq!(
            has_focus, item_check,
            "has_focus should see the focus handle the item returned at the last render"
        );
    }

    #[gpui::test]
    async fn test_active_item_notify_refreshes_swapped_focus_handles_of_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let other_focus_handle = other_pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        cx.run_until_parked();

        let item = cx.new(|cx| SwappingFocusItem::new(pane.downgrade(), cx));
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(item.clone()),
                false,
                false,
                None,
                window,
                cx,
            )
        });
        item.update(cx, |item, _| item.reads_pane = true);
        cx.run_until_parked();
        let reads_before_notify = item.read_with(cx, |item, _| item.pane_reads.get());

        let checks_before_draw = Rc::new(Cell::new(None));
        let _check_before_draw = cx.update(|window, cx| {
            let pane = pane.clone();
            let checks_before_draw = checks_before_draw.clone();
            window.observe(&item, cx, move |item, window, cx| {
                if checks_before_draw.get().is_some() {
                    return;
                }
                let reads_by_pane = item.read(cx).pane_reads.get();
                let pane = pane.read(cx);
                let item_check = pane.focus_handle.contains_focused(window, cx)
                    || item.read(cx).focus_handle(cx).contains_focused(window, cx);
                checks_before_draw.set(Some((
                    reads_by_pane,
                    pane.has_focus(window, cx),
                    item_check,
                )));
            })
        });
        cx.update(|window, cx| {
            item.update(cx, |item, cx| {
                item.swapped = true;
                window.focus(&item.unrendered_focus_handle, cx);
                cx.notify();
            })
        });

        let (reads_by_pane, has_focus, item_check) = checks_before_draw
            .get()
            .expect("the item notification should reach the test observer");
        assert!(
            reads_by_pane > reads_before_notify,
            "the pane should ask its notifying active item for its focus handle"
        );
        assert!(
            item_check,
            "the item's current focus handle is the focused one"
        );
        assert_eq!(
            has_focus, item_check,
            "has_focus should see the focus handle the active item returned when it notified"
        );
    }

    #[gpui::test]
    async fn test_refocusing_focused_child_after_activating_its_item_keeps_child_focused(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_label("A")
                .with_child_focus_handles(1, cx)
        });
        cx.update(|window, cx| {
            Pane::add_item(&pane, Box::new(item.clone()), true, true, None, window, cx)
        });
        cx.run_until_parked();
        let child_focus_handle = item.read_with(cx, |item, _| item.child_focus_handles[0].clone());
        cx.update(|window, cx| window.focus(&child_focus_handle, cx));
        cx.run_until_parked();
        assert!(cx.update(|window, _| child_focus_handle.is_focused(window)));

        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| pane.activate_item(0, true, true, window, cx));
            window.focus(&child_focus_handle, cx);
        });
        cx.run_until_parked();

        assert!(
            cx.update(|window, _| child_focus_handle.is_focused(window)),
            "focusing the child right after activating its item should win over the item root"
        );
    }

    #[gpui::test]
    async fn test_unfocused_pane_renders_and_removes_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let first = add_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, _| item.with_label("A"),
            cx,
        );
        let second = add_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, _| item.with_label("B"),
            cx,
        );
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let other_focus_handle = other_pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&other_focus_handle, cx));
        pane.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        let second_id = second.item_id();
        pane.update_in(cx, |pane, window, cx| {
            pane.remove_item(second_id, false, true, window, cx);
        });
        cx.run_until_parked();

        stop_reading_containers(&first, cx);
        stop_reading_containers(&second, cx);
        assert!(cx.update(|window, _| other_focus_handle.is_focused(window)));
        assert!(!item_is_focused(&first, cx));
        assert_item_labels(&pane, ["A*"], cx);
    }

    #[gpui::test]
    async fn test_split_and_move_focuses_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::FOCUS_HANDLE,
            |item, _| item.with_label("A"),
            cx,
        );
        pane.update_in(cx, |pane, window, cx| {
            pane.split(SplitDirection::Right, SplitMode::MovePane, window, cx)
        });
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > 0,
            "moving the only item into a split should focus it"
        );
        assert!(item_is_focused(&item, cx));
        workspace.read_with(cx, |workspace, _| assert_eq!(workspace.panes().len(), 2));
    }

    #[gpui::test]
    async fn test_reveal_in_project_panel_for_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::ACTIVE_PROJECT_PATH,
            |item, cx| {
                item.with_label("A")
                    .with_project_items(&[TestProjectItem::new(1, "A.txt", cx)])
            },
            cx,
        );
        let activated = Rc::new(Cell::new(false));
        let _subscription = cx.update(|_, cx| {
            let activated = activated.clone();
            cx.subscribe(&project, move |_, event, _| {
                if matches!(event, project::Event::ActivateProjectPanel) {
                    activated.set(true);
                }
            })
        });
        let focus_handle = pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&focus_handle, cx));
        cx.run_until_parked();

        cx.dispatch_action(RevealInProjectPanel { entry_id: None });
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > 0,
            "revealing the active item should read its project path"
        );
        assert!(activated.get());
    }

    #[gpui::test]
    async fn test_alternate_file_reopens_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::BUFFER_KIND | HookBits::PROJECT_ITEMS,
            |item, cx| {
                item.with_label("A")
                    .with_project_items(&[TestProjectItem::new(1, "A.txt", cx)])
            },
            cx,
        );
        pane.update(cx, |pane, _| pane.track_alternate_file_items());
        add_labeled_item(&pane, "B", false, cx);
        pane.update(cx, |pane, _| pane.track_alternate_file_items());
        let item_id = item.item_id();
        pane.update_in(cx, |pane, window, cx| {
            pane.remove_item(item_id, false, false, window, cx);
        });
        let focus_handle = pane.read_with(cx, |pane, cx| pane.focus_handle(cx));
        cx.update(|window, cx| window.focus(&focus_handle, cx));
        cx.run_until_parked();
        let reads_before = item.read_with(cx, |item, _| item.container_reads.get());

        cx.dispatch_action(AlternateFile);
        cx.run_until_parked();

        assert!(
            stop_reading_containers(&item, cx) > reads_before,
            "reopening the alternate file should add it to the pane"
        );
        assert_item_labels(&pane, ["B", "A*"], cx);
    }

    #[gpui::test]
    async fn test_close_clean_items_keeps_dirty_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let hooks = HookBits::IS_DIRTY
            | HookBits::ACTIVE_PROJECT_PATH
            | HookBits::PROJECT_ITEMS
            | HookBits::BUFFER_KIND;
        let workspace_handle = workspace.downgrade();
        let dirty = add_item_reading_its_containers(
            &pane,
            hooks,
            |item, _| {
                item.with_label("A")
                    .with_dirty(true)
                    .with_workspace_reader(workspace_handle.clone())
            },
            cx,
        );
        let clean = add_item_reading_its_containers(
            &pane,
            hooks,
            |item, _| item.with_label("B").with_workspace_reader(workspace_handle),
            cx,
        );
        add_labeled_item(&pane, "C", false, cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_clean_items(
                &CloseCleanItems {
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        assert!(stop_reading_containers(&dirty, cx) > 0);
        assert!(
            stop_reading_containers(&clean, cx) > 0,
            "closing clean items should ask every item whether it is dirty"
        );
        assert_item_labels(&pane, ["A*^"], cx);
    }

    #[gpui::test]
    async fn test_close_multibuffer_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let multibuffer = add_item_reading_its_containers(
            &pane,
            HookBits::BUFFER_KIND,
            |item, _| {
                item.with_label("A")
                    .with_buffer_kind(ItemBufferKind::Multibuffer)
            },
            cx,
        );
        let singleton = add_item_reading_its_containers(
            &pane,
            HookBits::BUFFER_KIND,
            |item, _| item.with_label("B"),
            cx,
        );

        pane.update_in(cx, |pane, window, cx| {
            pane.close_multibuffer_items(
                &CloseMultibufferItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        assert!(stop_reading_containers(&multibuffer, cx) > 0);
        assert!(
            stop_reading_containers(&singleton, cx) > 0,
            "closing multibuffers should ask every item for its buffer kind"
        );
        assert_item_labels(&pane, ["B*"], cx);
    }

    #[gpui::test]
    async fn test_close_items_for_project_path_with_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let project_item = cx.update(|_, cx| TestProjectItem::new(1, "A.txt", cx));
        let project_path = project_item
            .read_with(cx, |project_item, _| project_item.project_path.clone())
            .unwrap();
        let matching = add_item_reading_its_containers(
            &pane,
            HookBits::ACTIVE_PROJECT_PATH,
            |item, _| {
                item.with_label("A")
                    .with_project_items(std::slice::from_ref(&project_item))
            },
            cx,
        );
        let other = add_item_reading_its_containers(
            &pane,
            HookBits::ACTIVE_PROJECT_PATH,
            |item, cx| {
                item.with_label("B")
                    .with_project_items(&[TestProjectItem::new(2, "B.txt", cx)])
            },
            cx,
        );

        pane.update_in(cx, |pane, window, cx| {
            pane.close_items_for_project_path(&project_path, SaveIntent::Close, false, window, cx)
        })
        .await
        .unwrap();

        assert!(stop_reading_containers(&matching, cx) > 0);
        assert!(
            stop_reading_containers(&other, cx) > 0,
            "closing a project path should ask every item for its path"
        );
        assert_item_labels(&pane, ["B*"], cx);
    }

    #[gpui::test]
    async fn test_close_all_items_prompts_for_dirty_items_that_read_their_workspace(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let hooks = HookBits::IS_DIRTY | HookBits::PROJECT_ITEMS | HookBits::BUFFER_KIND;
        let workspace_handle = workspace.downgrade();
        let first = add_item_reading_its_containers(
            &pane,
            hooks,
            |item, cx| {
                item.with_label("A")
                    .with_dirty(true)
                    .with_workspace_reader(workspace_handle.clone())
                    .with_project_items(&[TestProjectItem::new_dirty(1, "A.txt", cx)])
            },
            cx,
        );
        let second = add_item_reading_its_containers(
            &pane,
            hooks,
            |item, cx| {
                item.with_label("B")
                    .with_dirty(true)
                    .with_workspace_reader(workspace_handle)
                    .with_project_items(&[TestProjectItem::new_dirty(2, "B.txt", cx)])
            },
            cx,
        );

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });
        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Discard all");
        close_task.await.unwrap();

        assert!(stop_reading_containers(&first, cx) > 0);
        assert!(
            stop_reading_containers(&second, cx) > 0,
            "closing dirty items should list their files in the prompt"
        );
        assert_item_labels(&pane, [], cx);
    }

    #[gpui::test]
    async fn test_close_item_by_id_prompts_after_failed_save_of_items_that_read_their_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_item_reading_its_containers(
            &pane,
            HookBits::PROJECT_ITEMS,
            |item, cx| {
                item.with_label("A")
                    .with_dirty(true)
                    .with_save_error("disk full")
                    .with_project_items(&[TestProjectItem::new_dirty(1, "A.txt", cx)])
            },
            cx,
        );
        let item_id = item.item_id();

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item_id, SaveIntent::Save, window, cx)
        });
        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Close Without Saving");
        close_task.await.unwrap();

        assert!(
            stop_reading_containers(&item, cx) > 0,
            "the failed save prompt should list the item's files"
        );
        assert_item_labels(&pane, [], cx);
    }

    fn double_click_tab(tab: &'static str, cx: &mut VisualTestContext) {
        let tab_bounds = cx
            .debug_bounds(tab)
            .unwrap_or_else(|| panic!("{tab} should have debug bounds"));
        for click_count in [1, 2] {
            cx.simulate_event(MouseDownEvent {
                position: tab_bounds.center(),
                button: MouseButton::Left,
                modifiers: Modifiers::default(),
                click_count,
                first_mouse: false,
            });
            cx.simulate_event(MouseUpEvent {
                position: tab_bounds.center(),
                button: MouseButton::Left,
                modifiers: Modifiers::default(),
                click_count,
            });
        }
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_double_click_tab_dispatches_action_of_item_reading_its_pane(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let item_b = add_item_reading_its_pane_on_tab_double_click(
            &workspace,
            &pane,
            "B",
            Some(Box::new(DoubleClickTestItem)),
            cx,
        );
        assert_item_labels(&pane, ["A", "B*"], cx);
        cx.run_until_parked();

        let dispatched = Rc::new(Cell::new(0));
        cx.update(|_, cx| {
            let dispatched = dispatched.clone();
            cx.on_action(move |_: &DoubleClickTestItem, _cx| {
                dispatched.set(dispatched.get() + 1);
            });
        });

        double_click_tab("TAB-1", cx);

        assert_item_labels(&pane, ["A", "B*"], cx);
        item_b.read_with(cx, |item, _| {
            assert_eq!(
                item.tab_actions_requests.get(),
                1,
                "the second click should ask the item for its double-click action once"
            );
        });
        assert_eq!(
            dispatched.get(),
            1,
            "the double-click should dispatch the item's action once"
        );
    }

    #[gpui::test]
    async fn test_double_click_tab_activates_item_reading_its_pane_without_action(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        let item_b =
            add_item_reading_its_pane_on_tab_double_click(&workspace, &pane, "B", None, cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, false, false, window, cx);
        });
        assert_item_labels(&pane, ["A*", "B"], cx);
        cx.run_until_parked();

        double_click_tab("TAB-1", cx);

        assert_item_labels(&pane, ["A", "B*"], cx);
        item_b.read_with(cx, |item, _| {
            assert_eq!(
                item.tab_actions_requests.get(),
                1,
                "the second click should ask the item for its double-click action once"
            );
        });
    }

    #[gpui::test]
    async fn test_double_click_inactive_tab_dispatches_action_once_item_renders(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_item_reading_its_pane_on_tab_double_click(
            &workspace,
            &pane,
            "B",
            Some(Box::new(DoubleClickTestItem)),
            cx,
        );
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, false, false, window, cx);
        });
        assert_item_labels(&pane, ["A*", "B"], cx);
        cx.run_until_parked();

        let dispatched = Rc::new(Cell::new(0));
        cx.update(|_, cx| {
            let dispatched = dispatched.clone();
            cx.on_action(move |_: &DoubleClickTestItem, _cx| {
                dispatched.set(dispatched.get() + 1);
            });
        });

        let tab_center = cx
            .debug_bounds("TAB-1")
            .expect("tab B should have debug bounds")
            .center();
        cx.update(|window, cx| {
            for click_count in [1, 2] {
                window.dispatch_event(
                    PlatformInput::MouseDown(MouseDownEvent {
                        position: tab_center,
                        button: MouseButton::Left,
                        modifiers: Modifiers::default(),
                        click_count,
                        first_mouse: false,
                    }),
                    cx,
                );
                window.dispatch_event(
                    PlatformInput::MouseUp(MouseUpEvent {
                        position: tab_center,
                        button: MouseButton::Left,
                        modifiers: Modifiers::default(),
                        click_count,
                    }),
                    cx,
                );
            }
            assert_eq!(
                dispatched.get(),
                0,
                "item B has not been drawn since the first click activated it"
            );
        });
        cx.run_until_parked();

        assert_item_labels(&pane, ["A", "B*"], cx);
        assert_eq!(
            dispatched.get(),
            1,
            "the action should run once item B has been drawn"
        );
    }

    #[test]
    fn test_tab_actions_double_click_entry_is_a_menu_entry() {
        let actions: TabActions = TabActions::builder()
            .entry("First", Box::new(DoubleClickTestItem))
            .double_click_entry("Second", Box::new(DoubleClickTestItem))
            .entry("Third", Box::new(DoubleClickTestItem))
            .into();

        assert_eq!(
            actions
                .entries()
                .map(|(label, _)| label.as_ref())
                .collect::<Vec<_>>(),
            ["First", "Second", "Third"]
        );
        let (_, second) = actions
            .entries()
            .nth(1)
            .expect("the double-click entry should be in the menu");
        assert!(
            actions
                .double_click_action()
                .is_some_and(|action| std::ptr::addr_eq(action, second)),
            "double-clicking should dispatch the entry declared for it, wherever it sits"
        );
        let without_double_click: TabActions = TabActions::builder()
            .entry("Only", Box::new(DoubleClickTestItem))
            .into();
        assert!(without_double_click.double_click_action().is_none());
    }

    #[gpui::test]
    async fn test_double_click_pinned_tab_bar_empty_space_creates_new_tab(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // The real NewFile handler lives in editor::init, which isn't initialized
        // in workspace tests. Register a global action handler that sets a flag so
        // we can verify the action is dispatched without depending on the editor crate.
        // TODO: If editor::init is ever available in workspace tests, remove this
        // flag and assert the resulting tab bar state directly instead.
        let new_file_dispatched = Rc::new(Cell::new(false));
        cx.update(|_, cx| {
            let new_file_dispatched = new_file_dispatched.clone();
            cx.on_action(move |_: &NewFile, _cx| {
                new_file_dispatched.set(true);
            });
        });

        set_pinned_tabs_separate_row(cx, true);

        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane
                .index_for_item_id(item_a.item_id())
                .expect("item A should exist");
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B*"], cx);
        cx.run_until_parked();

        let pinned_drop_target_bounds = cx
            .debug_bounds("pinned_tabs_border")
            .expect("pinned_tabs_border should have debug bounds");

        cx.simulate_event(MouseDownEvent {
            position: pinned_drop_target_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 2,
            first_mouse: false,
        });

        cx.run_until_parked();

        cx.simulate_event(MouseUpEvent {
            position: pinned_drop_target_bounds.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count: 2,
        });

        cx.run_until_parked();

        // TODO: If editor::init is ever available in workspace tests, replace this
        // with an assert_item_labels check that verifies a new tab is actually created.
        assert!(
            new_file_dispatched.get(),
            "Double-clicking pinned tab bar empty space should dispatch the new file action"
        );
    }

    #[gpui::test]
    async fn test_add_item_with_new_item(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // 1. Add with a destination index
        //   a. Add before the active item
        set_labeled_items(&pane, ["A", "B*", "C"], cx);
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| TestItem::new(cx).with_label("D"))),
                false,
                false,
                Some(0),
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["D*", "A", "B", "C"], cx);

        //   b. Add after the active item
        set_labeled_items(&pane, ["A", "B*", "C"], cx);
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| TestItem::new(cx).with_label("D"))),
                false,
                false,
                Some(2),
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["A", "B", "D*", "C"], cx);

        //   c. Add at the end of the item list (including off the length)
        set_labeled_items(&pane, ["A", "B*", "C"], cx);
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| TestItem::new(cx).with_label("D"))),
                false,
                false,
                Some(5),
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);

        // 2. Add without a destination index
        //   a. Add with active item at the start of the item list
        set_labeled_items(&pane, ["A*", "B", "C"], cx);
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| TestItem::new(cx).with_label("D"))),
                false,
                false,
                None,
                window,
                cx,
            );
        });
        set_labeled_items(&pane, ["A", "D*", "B", "C"], cx);

        //   b. Add with active item at the end of the item list
        set_labeled_items(&pane, ["A", "B", "C*"], cx);
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| TestItem::new(cx).with_label("D"))),
                false,
                false,
                None,
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);
    }

    #[gpui::test]
    async fn test_add_item_with_existing_item(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // 1. Add with a destination index
        //   1a. Add before the active item
        let [_, _, _, d] = set_labeled_items(&pane, ["A", "B*", "C", "D"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, d, false, false, Some(0), window, cx);
        });
        assert_item_labels(&pane, ["D*", "A", "B", "C"], cx);

        //   1b. Add after the active item
        let [_, _, _, d] = set_labeled_items(&pane, ["A", "B*", "C", "D"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, d, false, false, Some(2), window, cx);
        });
        assert_item_labels(&pane, ["A", "B", "D*", "C"], cx);

        //   1c. Add at the end of the item list (including off the length)
        let [a, _, _, _] = set_labeled_items(&pane, ["A", "B*", "C", "D"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, a, false, false, Some(5), window, cx);
        });
        assert_item_labels(&pane, ["B", "C", "D", "A*"], cx);

        //   1d. Add same item to active index
        let [_, b, _] = set_labeled_items(&pane, ["A", "B*", "C"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, b, false, false, Some(1), window, cx);
        });
        assert_item_labels(&pane, ["A", "B*", "C"], cx);

        //   1e. Add item to index after same item in last position
        let [_, _, c] = set_labeled_items(&pane, ["A", "B*", "C"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, c, false, false, Some(2), window, cx);
        });
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        // 2. Add without a destination index
        //   2a. Add with active item at the start of the item list
        let [_, _, _, d] = set_labeled_items(&pane, ["A*", "B", "C", "D"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, d, false, false, None, window, cx);
        });
        assert_item_labels(&pane, ["A", "D*", "B", "C"], cx);

        //   2b. Add with active item at the end of the item list
        let [a, _, _, _] = set_labeled_items(&pane, ["A", "B", "C", "D*"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, a, false, false, None, window, cx);
        });
        assert_item_labels(&pane, ["B", "C", "D", "A*"], cx);

        //   2c. Add active item to active item at end of list
        let [_, _, c] = set_labeled_items(&pane, ["A", "B", "C*"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, c, false, false, None, window, cx);
        });
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        //   2d. Add active item to active item at start of list
        let [a, _, _] = set_labeled_items(&pane, ["A*", "B", "C"], cx);
        cx.update(|window, cx| {
            Pane::add_item(&pane, a, false, false, None, window, cx);
        });
        assert_item_labels(&pane, ["A*", "B", "C"], cx);
    }

    #[gpui::test]
    async fn test_move_item(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let [first_item, _, _] = set_labeled_items(&pane, ["A", "B*", "C"], cx);

        let add_item_event_count = Rc::new(Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&pane, {
                let add_item_event_count = add_item_event_count.clone();
                move |_pane, event: &Event, _cx| {
                    if matches!(event, Event::AddItem { .. }) {
                        add_item_event_count.set(add_item_event_count.get() + 1);
                    }
                }
            })
        });

        cx.update(|window, cx| {
            // move pane
            Pane::add_item(&pane, first_item, false, false, Some(1), window, cx)
        });

        assert_item_labels(&pane, ["B", "A*", "C"], cx);
        assert_eq!(add_item_event_count.get(), 0);

        add_labeled_item(&pane, "D", false, cx);
        assert_eq!(add_item_event_count.get(), 1);
    }

    #[gpui::test]
    async fn test_move_item_to_different_pane(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane1 = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let pane2 = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane1.clone(), SplitDirection::Right, window, cx)
        });

        let item_a = cx.update(|window, cx| {
            let item = Box::new(cx.new(|cx| {
                TestItem::new(cx)
                    .with_buffer_kind(ItemBufferKind::Singleton)
                    .with_label("a")
                    .with_project_items(&[TestProjectItem::new(1, "one.txt", cx)])
            }));
            Pane::add_item(&pane1, item.clone(), false, false, None, window, cx);
            item
        });

        cx.update(|window, cx| {
            let item = Box::new(cx.new(|cx| {
                TestItem::new(cx)
                    .with_buffer_kind(ItemBufferKind::Singleton)
                    .with_label("b")
                    .with_project_items(&[TestProjectItem::new(1, "one.txt", cx)])
            }));
            Pane::add_item(&pane2, item.clone(), false, false, None, window, cx);
            item
        });

        assert_item_labels(&pane1, ["a*"], cx);
        assert_item_labels(&pane2, ["b*"], cx);

        let add_item_event_count = Rc::new(Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&pane2, {
                let add_item_event_count = add_item_event_count.clone();
                move |_pane, event: &Event, _cx| {
                    if matches!(event, Event::AddItem { .. }) {
                        add_item_event_count.set(add_item_event_count.get() + 1);
                    }
                }
            })
        });
        workspace.update_in(cx, |_, window, cx| {
            move_item(
                &pane1,
                &pane2,
                item_a.clone().entity_id(),
                2,
                true,
                window,
                cx,
            );
        });

        assert_item_labels(&pane1, [], cx);
        assert_item_labels(&pane2, ["a*"], cx);

        assert_eq!(add_item_event_count.get(), 1);

        let pane_holding_item_a = workspace.read_with(cx, |workspace, _| {
            let pane_id = workspace.pane_for_item_id(item_a.item_id()).unwrap();
            pane_id
        });
        assert_eq!(pane_holding_item_a.entity_id(), pane2.entity_id());
    }

    #[gpui::test]
    async fn test_add_item_with_same_project_entries(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // singleton view
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| {
                    TestItem::new(cx)
                        .with_buffer_kind(ItemBufferKind::Singleton)
                        .with_label("buffer 1")
                        .with_project_items(&[TestProjectItem::new(1, "one.txt", cx)])
                })),
                false,
                false,
                None,
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["buffer 1*"], cx);

        // new singleton view with the same project entry
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| {
                    TestItem::new(cx)
                        .with_buffer_kind(ItemBufferKind::Singleton)
                        .with_label("buffer 1")
                        .with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
                })),
                false,
                false,
                None,
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["buffer 1*"], cx);

        // new singleton view with different project entry
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| {
                    TestItem::new(cx)
                        .with_buffer_kind(ItemBufferKind::Singleton)
                        .with_label("buffer 2")
                        .with_project_items(&[TestProjectItem::new(2, "2.txt", cx)])
                })),
                false,
                false,
                None,
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["buffer 1", "buffer 2*"], cx);

        // new multibuffer view with the same project entry
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| {
                    TestItem::new(cx)
                        .with_buffer_kind(ItemBufferKind::Multibuffer)
                        .with_label("multibuffer 1")
                        .with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
                })),
                false,
                false,
                None,
                window,
                cx,
            );
        });
        assert_item_labels(&pane, ["buffer 1", "buffer 2", "multibuffer 1*"], cx);

        // another multibuffer view with the same project entry
        cx.update(|window, cx| {
            Pane::add_item(
                &pane,
                Box::new(cx.new(|cx| {
                    TestItem::new(cx)
                        .with_buffer_kind(ItemBufferKind::Multibuffer)
                        .with_label("multibuffer 1b")
                        .with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
                })),
                false,
                false,
                None,
                window,
                cx,
            );
        });
        assert_item_labels(
            &pane,
            ["buffer 1", "buffer 2", "multibuffer 1", "multibuffer 1b*"],
            cx,
        );
    }

    #[gpui::test]
    async fn test_remove_item_ordering_history(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        add_labeled_item(&pane, "D", false, cx);
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(1, false, false, window, cx)
        });
        add_labeled_item(&pane, "1", false, cx);
        assert_item_labels(&pane, ["A", "B", "1*", "C", "D"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "B*", "C", "D"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(3, false, false, window, cx)
        });
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "B*", "C"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A*"], cx);
    }

    #[gpui::test]
    async fn test_remove_item_ordering_neighbour(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update_global::<SettingsStore, ()>(|s, cx| {
            s.update_user_settings(cx, |s| {
                s.tabs.get_or_insert_default().activate_on_close = Some(ActivateOnClose::Neighbour);
            });
        });
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        add_labeled_item(&pane, "D", false, cx);
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(1, false, false, window, cx)
        });
        add_labeled_item(&pane, "1", false, cx);
        assert_item_labels(&pane, ["A", "B", "1*", "C", "D"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "B", "C*", "D"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(3, false, false, window, cx)
        });
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "B*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A*"], cx);
    }

    #[gpui::test]
    async fn test_remove_item_ordering_left_neighbour(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update_global::<SettingsStore, ()>(|s, cx| {
            s.update_user_settings(cx, |s| {
                s.tabs.get_or_insert_default().activate_on_close =
                    Some(ActivateOnClose::LeftNeighbour);
            });
        });
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        add_labeled_item(&pane, "D", false, cx);
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(1, false, false, window, cx)
        });
        add_labeled_item(&pane, "1", false, cx);
        assert_item_labels(&pane, ["A", "B", "1*", "C", "D"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "B*", "C", "D"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(3, false, false, window, cx)
        });
        assert_item_labels(&pane, ["A", "B", "C", "D*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(0, false, false, window, cx)
        });
        assert_item_labels(&pane, ["A*", "B", "C"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["B*", "C"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["C*"], cx);
    }

    #[gpui::test]
    async fn test_close_inactive_items(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A*!"], cx);

        let item_b = add_labeled_item(&pane, "B", false, cx);
        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_b.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
        });
        assert_item_labels(&pane, ["A!", "B*!"], cx);

        add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "C*"], cx);

        add_labeled_item(&pane, "D", false, cx);
        add_labeled_item(&pane, "E", false, cx);
        assert_item_labels(&pane, ["A!", "B!", "C", "D", "E*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_other_items(
                &CloseOtherItems {
                    save_intent: None,
                    close_pinned: false,
                },
                None,
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A!", "B!", "E*"], cx);
    }

    #[gpui::test]
    async fn test_running_close_inactive_items_via_an_inactive_item(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        assert_item_labels(&pane, ["A*"], cx);

        let item_b = add_labeled_item(&pane, "B", false, cx);
        assert_item_labels(&pane, ["A", "B*"], cx);

        add_labeled_item(&pane, "C", false, cx);
        add_labeled_item(&pane, "D", false, cx);
        add_labeled_item(&pane, "E", false, cx);
        assert_item_labels(&pane, ["A", "B", "C", "D", "E*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_other_items(
                &CloseOtherItems {
                    save_intent: None,
                    close_pinned: false,
                },
                Some(item_b.item_id()),
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["B*"], cx);
    }

    #[gpui::test]
    async fn test_close_other_items_unpreviews_active_item(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        let item_c = add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update(cx, |pane, cx| {
            pane.set_preview_item_id(Some(item_c.item_id()), cx);
        });
        assert!(pane.read_with(cx, |pane, _| pane.preview_item_id()
            == Some(item_c.item_id())));

        pane.update_in(cx, |pane, window, cx| {
            pane.close_other_items(
                &CloseOtherItems {
                    save_intent: None,
                    close_pinned: false,
                },
                Some(item_c.item_id()),
                window,
                cx,
            )
        })
        .await
        .unwrap();

        assert!(pane.read_with(cx, |pane, _| pane.preview_item_id().is_none()));
        assert_item_labels(&pane, ["C*"], cx);
    }

    #[gpui::test]
    async fn test_close_clean_items(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", true, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", true, cx);
        add_labeled_item(&pane, "D", false, cx);
        add_labeled_item(&pane, "E", false, cx);
        assert_item_labels(&pane, ["A^", "B", "C^", "D", "E*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_clean_items(
                &CloseCleanItems {
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A^", "C*^"], cx);
    }

    #[gpui::test]
    async fn test_close_items_to_the_left(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_labeled_items(&pane, ["A", "B", "C*", "D", "E"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_items_to_the_left_by_id(
                None,
                &CloseItemsToTheLeft {
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["C*", "D", "E"], cx);
    }

    #[gpui::test]
    async fn test_close_items_to_the_right(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        set_labeled_items(&pane, ["A", "B", "C*", "D", "E"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_items_to_the_right_by_id(
                None,
                &CloseItemsToTheRight {
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A", "B", "C*"], cx);
    }

    #[gpui::test]
    async fn test_close_all_items(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A*!"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.unpin_tab_at(ix, window, cx);
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        assert_item_labels(&pane, [], cx);

        add_labeled_item(&pane, "A", true, cx).update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(1, "A.txt", cx))
        });
        add_labeled_item(&pane, "B", true, cx).update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(2, "B.txt", cx))
        });
        add_labeled_item(&pane, "C", true, cx).update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(3, "C.txt", cx))
        });
        assert_item_labels(&pane, ["A^", "B^", "C*^"], cx);

        let save = pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Save all");
        save.await.unwrap();
        assert_item_labels(&pane, [], cx);

        add_labeled_item(&pane, "A", true, cx);
        add_labeled_item(&pane, "B", true, cx);
        add_labeled_item(&pane, "C", true, cx);
        assert_item_labels(&pane, ["A^", "B^", "C*^"], cx);
        let save = pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Discard all");
        save.await.unwrap();
        assert_item_labels(&pane, [], cx);

        add_labeled_item(&pane, "A", true, cx).update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(1, "A.txt", cx))
        });
        add_labeled_item(&pane, "B", true, cx).update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(2, "B.txt", cx))
        });
        add_labeled_item(&pane, "C", true, cx).update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(3, "C.txt", cx))
        });
        assert_item_labels(&pane, ["A^", "B^", "C*^"], cx);

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Discard all");
        close_task.await.unwrap();
        assert_item_labels(&pane, [], cx);

        add_labeled_item(&pane, "Clean1", false, cx);
        add_labeled_item(&pane, "Dirty", true, cx).update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(1, "Dirty.txt", cx))
        });
        add_labeled_item(&pane, "Clean2", false, cx);
        assert_item_labels(&pane, ["Clean1", "Dirty^", "Clean2*"], cx);

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        close_task.await.unwrap();
        assert_item_labels(&pane, ["Dirty*^"], cx);
    }

    #[gpui::test]
    async fn test_discard_all_reloads_from_disk(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", true, cx);
        item_a.update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(1, "A.txt", cx))
        });
        let item_b = add_labeled_item(&pane, "B", true, cx);
        item_b.update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(2, "B.txt", cx))
        });
        assert_item_labels(&pane, ["A^", "B*^"], cx);

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Discard all");
        close_task.await.unwrap();
        assert_item_labels(&pane, [], cx);

        item_a.read_with(cx, |item, _| {
            assert_eq!(item.reload_count, 1, "item A should have been reloaded");
            assert!(
                !item.is_dirty,
                "item A should no longer be dirty after reload"
            );
        });
        item_b.read_with(cx, |item, _| {
            assert_eq!(item.reload_count, 1, "item B should have been reloaded");
            assert!(
                !item.is_dirty,
                "item B should no longer be dirty after reload"
            );
        });
    }

    #[gpui::test]
    async fn test_dont_save_single_file_reloads_from_disk(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_labeled_item(&pane, "Dirty", true, cx);
        item.update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(1, "Dirty.txt", cx))
        });
        assert_item_labels(&pane, ["Dirty*^"], cx);

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item.item_id(), SaveIntent::Close, window, cx)
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Don't Save");
        close_task.await.unwrap();
        assert_item_labels(&pane, [], cx);

        item.read_with(cx, |item, _| {
            assert_eq!(item.reload_count, 1, "item should have been reloaded");
            assert!(
                !item.is_dirty,
                "item should no longer be dirty after reload"
            );
        });
    }

    #[gpui::test]
    async fn test_format_runs_on_first_save_of_new_file(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_labeled_item(&pane, "untitled", true, cx);
        item.update(cx, |item, cx| {
            item.project_items.push(TestProjectItem::new_untitled(cx));
        });
        assert_item_labels(&pane, ["untitled*^"], cx);

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item.item_id(), SaveIntent::Save, window, cx)
        });

        cx.executor().run_until_parked();
        cx.simulate_new_path_selection(|_| Some(Default::default()));
        close_task.await.unwrap();

        item.read_with(cx, |item, _| {
            assert_eq!(item.save_as_count, 1);
            assert_eq!(
                item.save_count, 1,
                "formatter should run after the file is given a path on first save"
            );
        });
    }

    #[gpui::test]
    async fn test_save_as_keeps_destination_tab_until_save_succeeds(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/root"),
            serde_json::json!({ "dest.txt": "disk" }),
        )
        .await;
        let project = Project::test(fs.clone(), [util::path!("/root").as_ref()], cx).await;
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        for (save_fails, destination_dirty) in [(true, true), (false, false), (false, true)] {
            let destination = cx.update(|window, cx| {
                let destination = Box::new(cx.new(|cx| {
                    TestItem::new(cx)
                        .with_label("dest")
                        .with_dirty(destination_dirty)
                        .with_project_items(&[TestProjectItem::new_in_worktree(
                            1,
                            "dest.txt",
                            worktree_id,
                            cx,
                        )])
                }));
                Pane::add_item(&pane, destination.clone(), false, false, None, window, cx);
                destination
            });
            let source = cx.update(|window, cx| {
                let source = Box::new(cx.new(|cx| {
                    let source = TestItem::new(cx)
                        .with_label("untitled")
                        .with_dirty(true)
                        .with_project_items(&[TestProjectItem::new_untitled(cx)]);
                    if save_fails {
                        let fs = fs.clone();
                        source.with_save_as_callback(move |_, _, expected, cx| {
                            assert!(expected.is_some(), "destination identity was captured");
                            let fs = fs.clone();
                            cx.background_spawn(async move {
                                fs.insert_file(
                                    util::path!("/root/dest.txt"),
                                    b"external replacement".to_vec(),
                                )
                                .await;
                                Err(anyhow::anyhow!("destination changed"))
                            })
                        })
                    } else {
                        source
                    }
                }));
                Pane::add_item(&pane, source.clone(), true, true, None, window, cx);
                source
            });

            let save_task = pane.update_in(cx, |_, window, cx| {
                let pane = cx.entity();
                let project = project.clone();
                let source = source.clone();
                window.spawn(cx, async move |cx| {
                    Pane::save_item(project, pane, &*source, SaveIntent::Save, cx).await
                })
            });
            cx.executor().run_until_parked();
            cx.simulate_new_path_selection(|_| Some(PathBuf::from(util::path!("/root/dest.txt"))));
            let result = save_task.await;

            let destination_open = pane.read_with(cx, |pane, _| {
                pane.index_for_item_id(destination.item_id()).is_some()
            });
            if save_fails {
                assert!(result.is_err());
                assert!(
                    destination_open,
                    "a failed Save As must keep the destination"
                );
                assert!(destination.read_with(cx, |item, _| item.is_dirty));
                assert_eq!(
                    fs.load(std::path::Path::new(util::path!("/root/dest.txt")))
                        .await
                        .unwrap(),
                    "external replacement",
                    "a failed Save As must not overwrite the replacement"
                );
            } else if destination_dirty {
                result.unwrap();
                assert!(
                    destination_open,
                    "a successful Save As must not discard unsaved destination edits"
                );
            } else {
                result.unwrap();
                assert!(
                    !destination_open,
                    "a successful Save As replaces a clean destination"
                );
            }

            pane.update_in(cx, |pane, window, cx| {
                for item_id in [source.item_id(), destination.item_id()] {
                    pane.remove_item(item_id, false, false, window, cx);
                }
            });
        }
    }

    #[gpui::test]
    async fn test_save_as_replaces_clean_destinations_in_every_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/root"),
            serde_json::json!({ "dest.txt": "disk" }),
        )
        .await;
        let project = Project::test(fs, [util::path!("/root").as_ref()], cx).await;
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        let third_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(other_pane.clone(), SplitDirection::Down, window, cx)
        });

        let add_destination = |pane: &Entity<Pane>, dirty: bool, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let destination = Box::new(cx.new(|cx| {
                    TestItem::new(cx)
                        .with_label("dest")
                        .with_dirty(dirty)
                        .with_project_items(&[TestProjectItem::new_in_worktree(
                            1,
                            "dest.txt",
                            worktree_id,
                            cx,
                        )])
                }));
                Pane::add_item(pane, destination.clone(), false, false, None, window, cx);
                destination
            })
        };
        let clean_destination = add_destination(&other_pane, false, cx);
        let dirty_destination = add_destination(&third_pane, true, cx);
        let source = cx.update(|window, cx| {
            let source = Box::new(cx.new(|cx| {
                TestItem::new(cx)
                    .with_label("untitled")
                    .with_dirty(true)
                    .with_project_items(&[TestProjectItem::new_untitled(cx)])
            }));
            Pane::add_item(&pane, source.clone(), true, true, None, window, cx);
            source
        });

        let save_task = pane.update_in(cx, |_, window, cx| {
            let pane = cx.entity();
            let project = project.clone();
            let source = source.clone();
            window.spawn(cx, async move |cx| {
                Pane::save_item(project, pane, &*source, SaveIntent::Save, cx).await
            })
        });
        cx.executor().run_until_parked();
        cx.simulate_new_path_selection(|_| Some(PathBuf::from(util::path!("/root/dest.txt"))));
        save_task.await.unwrap();

        other_pane.read_with(cx, |other_pane, _| {
            assert!(
                other_pane
                    .index_for_item_id(clean_destination.item_id())
                    .is_none(),
                "a clean view of the replaced file in another pane is closed"
            );
        });
        third_pane.read_with(cx, |third_pane, _| {
            assert!(
                third_pane
                    .index_for_item_id(dirty_destination.item_id())
                    .is_some(),
                "a view with unsaved edits is kept"
            );
        });
    }

    fn save_item_in_window(
        project: &Entity<Project>,
        pane: &Entity<Pane>,
        item: &Entity<TestItem>,
        save_intent: SaveIntent,
        cx: &mut VisualTestContext,
    ) -> Task<Result<bool>> {
        pane.update_in(cx, |_, window, cx| {
            let pane = cx.entity();
            let project = project.clone();
            let item = item.clone();
            window.spawn(cx, async move |cx| {
                Pane::save_item(project, pane, &item, save_intent, cx).await
            })
        })
    }

    #[gpui::test]
    async fn test_save_item_calls_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        for (save_intent, has_conflict, has_deleted_file, answer, hooks, saves, reloads) in [
            (
                SaveIntent::Overwrite,
                false,
                false,
                None,
                HookBits::SAVE,
                1,
                0,
            ),
            (SaveIntent::Skip, false, false, None, HookBits::RELOAD, 0, 1),
            (
                SaveIntent::Save,
                true,
                false,
                Some("Overwrite"),
                HookBits::SAVE,
                1,
                0,
            ),
            (
                SaveIntent::Save,
                true,
                false,
                Some("Discard Edits"),
                HookBits::RELOAD,
                0,
                1,
            ),
            (
                SaveIntent::Save,
                true,
                true,
                Some("Save"),
                HookBits::SAVE,
                1,
                0,
            ),
            (
                SaveIntent::Close,
                false,
                false,
                Some("Don't Save"),
                HookBits::CAN_SAVE | HookBits::PROJECT_ITEMS | HookBits::RELOAD,
                0,
                1,
            ),
        ] {
            let item = add_item_reading_its_containers(
                &pane,
                hooks,
                |item, cx| {
                    let mut item = item
                        .with_label("A")
                        .with_dirty(true)
                        .with_conflict(has_conflict)
                        .with_project_items(&[TestProjectItem::new_dirty(1, "A.txt", cx)]);
                    item.set_has_deleted_file(has_deleted_file);
                    item
                },
                cx,
            );

            let save_task = save_item_in_window(&project, &pane, &item, save_intent, cx);
            cx.run_until_parked();
            if let Some(answer) = answer {
                cx.simulate_prompt_answer(answer);
            }
            assert!(
                save_task.await.unwrap(),
                "{save_intent:?} with answer {answer:?} should finish the save"
            );

            item.read_with(cx, |item, _| {
                assert_eq!(
                    (item.save_count, item.reload_count),
                    (saves, reloads),
                    "{save_intent:?} with answer {answer:?}"
                );
            });
            assert!(
                stop_reading_containers(&item, cx) > 0,
                "{save_intent:?} with answer {answer:?} should run the item's hooks"
            );
            pane.update_in(cx, |pane, window, cx| {
                pane.remove_item(item.item_id(), false, false, window, cx)
            });
        }
    }

    #[gpui::test]
    async fn test_save_as_calls_items_that_read_their_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/root"),
            serde_json::json!({ "dest.txt": "disk" }),
        )
        .await;
        let project = Project::test(fs, [util::path!("/root").as_ref()], cx).await;
        let worktree_id = project.update(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });

        let destination = add_item_reading_its_containers(
            &other_pane,
            HookBits::IS_DIRTY,
            |item, cx| {
                item.with_label("dest")
                    .with_project_items(&[TestProjectItem::new_in_worktree(
                        1,
                        "dest.txt",
                        worktree_id,
                        cx,
                    )])
            },
            cx,
        );
        let source = add_item_reading_its_containers(
            &pane,
            HookBits::SAVE_AS | HookBits::SAVE,
            |item, cx| {
                item.with_label("untitled")
                    .with_dirty(true)
                    .with_project_items(&[TestProjectItem::new_untitled(cx)])
            },
            cx,
        );

        let save_task = save_item_in_window(&project, &pane, &source, SaveIntent::Save, cx);
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(PathBuf::from(util::path!("/root/dest.txt"))));
        assert!(save_task.await.unwrap());

        other_pane.read_with(cx, |other_pane, _| {
            assert!(
                other_pane
                    .index_for_item_id(destination.item_id())
                    .is_none(),
                "the clean destination is replaced"
            );
        });
        source.read_with(cx, |source, _| {
            assert_eq!((source.save_as_count, source.save_count), (1, 1));
        });
        assert!(
            stop_reading_containers(&source, cx) > 0,
            "saving should run the source's save hooks"
        );
        assert!(
            stop_reading_containers(&destination, cx) > 0,
            "replacing the destination should ask whether it is dirty"
        );
    }

    #[gpui::test]
    async fn test_format_does_not_run_on_first_save_when_save_without_format(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = add_labeled_item(&pane, "untitled", true, cx);
        item.update(cx, |item, cx| {
            item.project_items.push(TestProjectItem::new_untitled(cx));
        });
        assert_item_labels(&pane, ["untitled*^"], cx);

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item.item_id(), SaveIntent::SaveWithoutFormat, window, cx)
        });

        cx.executor().run_until_parked();
        cx.simulate_new_path_selection(|_| Some(Default::default()));
        close_task.await.unwrap();

        item.read_with(cx, |item, _| {
            assert_eq!(item.save_as_count, 1);
            assert_eq!(
                item.save_count, 0,
                "formatter should not run when SaveWithoutFormat is used"
            );
        });
    }

    #[gpui::test]
    async fn test_discard_does_not_reload_multibuffer(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let singleton_item = cx.update(|window, cx| {
            let item = Box::new(cx.new(|cx| {
                TestItem::new(cx)
                    .with_label("Singleton")
                    .with_dirty(true)
                    .with_buffer_kind(ItemBufferKind::Singleton)
            }));
            Pane::add_item(&pane, item.clone(), false, false, None, window, cx);
            item
        });
        singleton_item.update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(1, "Singleton.txt", cx))
        });

        let multi_item = cx.update(|window, cx| {
            let item = Box::new(cx.new(|cx| {
                TestItem::new(cx)
                    .with_label("Multi")
                    .with_dirty(true)
                    .with_buffer_kind(ItemBufferKind::Multibuffer)
            }));
            Pane::add_item(&pane, item.clone(), false, false, None, window, cx);
            item
        });
        multi_item.update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(2, "Multi.txt", cx))
        });

        let close_task = pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Discard all");
        close_task.await.unwrap();
        assert_item_labels(&pane, [], cx);

        singleton_item.read_with(cx, |item, _| {
            assert_eq!(item.reload_count, 1, "singleton should have been reloaded");
            assert!(
                !item.is_dirty,
                "singleton should no longer be dirty after reload"
            );
        });
        multi_item.read_with(cx, |item, _| {
            assert_eq!(
                item.reload_count, 0,
                "multibuffer should not have been reloaded"
            );
        });
    }

    #[gpui::test]
    async fn test_close_multibuffer_items(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let add_labeled_item = |pane: &Entity<Pane>,
                                label,
                                is_dirty,
                                kind: ItemBufferKind,
                                cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let labeled_item = Box::new(cx.new(|cx| {
                    TestItem::new(cx)
                        .with_label(label)
                        .with_dirty(is_dirty)
                        .with_buffer_kind(kind)
                }));
                Pane::add_item(pane, labeled_item.clone(), false, false, None, window, cx);
                labeled_item
            })
        };

        let item_a = add_labeled_item(&pane, "A", false, ItemBufferKind::Multibuffer, cx);
        add_labeled_item(&pane, "B", false, ItemBufferKind::Multibuffer, cx);
        add_labeled_item(&pane, "C", false, ItemBufferKind::Singleton, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
            pane.close_multibuffer_items(
                &CloseMultibufferItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, ["A!", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.unpin_tab_at(ix, window, cx);
            pane.close_multibuffer_items(
                &CloseMultibufferItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        assert_item_labels(&pane, ["C*"], cx);

        add_labeled_item(&pane, "A", true, ItemBufferKind::Singleton, cx).update(cx, |item, cx| {
            item.project_items
                .push(TestProjectItem::new_dirty(1, "A.txt", cx))
        });
        add_labeled_item(&pane, "B", true, ItemBufferKind::Multibuffer, cx).update(
            cx,
            |item, cx| {
                item.project_items
                    .push(TestProjectItem::new_dirty(2, "B.txt", cx))
            },
        );
        add_labeled_item(&pane, "D", true, ItemBufferKind::Multibuffer, cx).update(
            cx,
            |item, cx| {
                item.project_items
                    .push(TestProjectItem::new_dirty(3, "D.txt", cx))
            },
        );
        assert_item_labels(&pane, ["C", "A^", "B^", "D*^"], cx);

        let save = pane.update_in(cx, |pane, window, cx| {
            pane.close_multibuffer_items(
                &CloseMultibufferItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Save all");
        save.await.unwrap();
        assert_item_labels(&pane, ["C", "A*^"], cx);

        add_labeled_item(&pane, "B", true, ItemBufferKind::Multibuffer, cx).update(
            cx,
            |item, cx| {
                item.project_items
                    .push(TestProjectItem::new_dirty(2, "B.txt", cx))
            },
        );
        add_labeled_item(&pane, "D", true, ItemBufferKind::Multibuffer, cx).update(
            cx,
            |item, cx| {
                item.project_items
                    .push(TestProjectItem::new_dirty(3, "D.txt", cx))
            },
        );
        assert_item_labels(&pane, ["C", "A^", "B^", "D*^"], cx);
        let save = pane.update_in(cx, |pane, window, cx| {
            pane.close_multibuffer_items(
                &CloseMultibufferItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        });

        cx.executor().run_until_parked();
        cx.simulate_prompt_answer("Discard all");
        save.await.unwrap();
        assert_item_labels(&pane, ["C", "A*^"], cx);
    }

    #[gpui::test]
    async fn test_close_with_save_intent(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let a = cx.update(|_, cx| TestProjectItem::new_dirty(1, "A.txt", cx));
        let b = cx.update(|_, cx| TestProjectItem::new_dirty(1, "B.txt", cx));
        let c = cx.update(|_, cx| TestProjectItem::new_dirty(1, "C.txt", cx));

        add_labeled_item(&pane, "AB", true, cx).update(cx, |item, _| {
            item.project_items.push(a.clone());
            item.project_items.push(b.clone());
        });
        add_labeled_item(&pane, "C", true, cx)
            .update(cx, |item, _| item.project_items.push(c.clone()));
        assert_item_labels(&pane, ["AB^", "C*^"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: Some(SaveIntent::Save),
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        assert_item_labels(&pane, [], cx);
        cx.update(|_, cx| {
            assert!(!a.read(cx).is_dirty);
            assert!(!b.read(cx).is_dirty);
            assert!(!c.read(cx).is_dirty);
        });
    }

    #[gpui::test]
    async fn test_new_tab_scrolls_into_view_completely(cx: &mut TestAppContext) {
        // Arrange
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        cx.simulate_resize(size(px(300.), px(300.)));

        add_labeled_item(&pane, "untitled", false, cx);
        add_labeled_item(&pane, "untitled", false, cx);
        add_labeled_item(&pane, "untitled", false, cx);
        add_labeled_item(&pane, "untitled", false, cx);
        // Act: this should trigger a scroll
        add_labeled_item(&pane, "untitled", false, cx);
        // Assert
        let tab_bar_scroll_handle =
            pane.update_in(cx, |pane, _window, _cx| pane.tab_bar_scroll_handle.clone());
        assert_eq!(tab_bar_scroll_handle.children_count(), 6);
        let tab_bounds = cx.debug_bounds("TAB-4").unwrap();
        let new_tab_button_bounds = cx.debug_bounds("ICON-Plus").unwrap();
        let scroll_bounds = tab_bar_scroll_handle.bounds();
        let scroll_offset = tab_bar_scroll_handle.offset();
        assert!(scroll_offset.x < px(0.));
        assert!(scroll_offset.x >= -tab_bar_scroll_handle.max_offset().x);
        assert!(tab_bounds.left() >= scroll_bounds.left());
        assert!(tab_bounds.right() <= scroll_bounds.right());
        assert!(
            !tab_bounds.intersects(&new_tab_button_bounds),
            "Tab should not overlap with the new tab button, if this is failing check if there's been a redesign!"
        );
    }

    #[gpui::test]
    async fn test_pinned_tabs_scroll_to_item_uses_correct_index(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        cx.simulate_resize(size(px(400.), px(300.)));

        for label in ["A", "B", "C"] {
            add_labeled_item(&pane, label, false, cx);
        }

        pane.update_in(cx, |pane, window, cx| {
            pane.pin_tab_at(0, window, cx);
            pane.pin_tab_at(1, window, cx);
            pane.pin_tab_at(2, window, cx);
        });

        for label in ["D", "E", "F", "G", "H", "I", "J", "K"] {
            add_labeled_item(&pane, label, false, cx);
        }

        assert_item_labels(
            &pane,
            ["A!", "B!", "C!", "D", "E", "F", "G", "H", "I", "J", "K*"],
            cx,
        );

        cx.run_until_parked();

        // Verify overflow exists (precondition for scroll test)
        let scroll_handle =
            pane.update_in(cx, |pane, _window, _cx| pane.tab_bar_scroll_handle.clone());
        assert!(
            scroll_handle.max_offset().x > px(0.),
            "Test requires tab overflow to verify scrolling. Increase tab count or reduce window width."
        );

        // Activate a different tab first, then activate K
        // This ensures we're not just re-activating an already-active tab
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(3, true, true, window, cx);
        });
        cx.run_until_parked();

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(10, true, true, window, cx);
        });
        cx.run_until_parked();

        let scroll_handle =
            pane.update_in(cx, |pane, _window, _cx| pane.tab_bar_scroll_handle.clone());
        let k_tab_bounds = cx.debug_bounds("TAB-10").unwrap();
        let scroll_bounds = scroll_handle.bounds();

        assert!(
            k_tab_bounds.left() >= scroll_bounds.left(),
            "Active tab K should be scrolled into view"
        );
    }

    #[gpui::test]
    async fn test_close_all_items_including_pinned(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());

        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item_a = add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            let ix = pane.index_for_item_id(item_a.item_id()).unwrap();
            pane.pin_tab_at(ix, window, cx);
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: true,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
        assert_item_labels(&pane, [], cx);
    }

    #[gpui::test]
    async fn test_close_pinned_tab_with_non_pinned_in_same_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // Non-pinned tabs in same pane
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.pin_tab_at(0, window, cx);
        });
        set_labeled_items(&pane, ["A*", "B", "C"], cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
            .unwrap();
        });
        // Non-pinned tab should be active
        assert_item_labels(&pane, ["A!", "B*", "C"], cx);
    }

    #[gpui::test]
    async fn test_close_pinned_tab_with_non_pinned_in_different_pane(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // No non-pinned tabs in same pane, non-pinned tabs in another pane
        let pane1 = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let pane2 = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane1.clone(), SplitDirection::Right, window, cx)
        });
        add_labeled_item(&pane1, "A", false, cx);
        pane1.update_in(cx, |pane, window, cx| {
            pane.pin_tab_at(0, window, cx);
        });
        set_labeled_items(&pane1, ["A*"], cx);
        add_labeled_item(&pane2, "B", false, cx);
        set_labeled_items(&pane2, ["B"], cx);
        pane1.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
            .unwrap();
        });
        //  Non-pinned tab of other pane should be active
        assert_item_labels(&pane2, ["B*"], cx);
    }

    #[gpui::test]
    async fn test_close_pinned_tab_while_workspace_is_leased(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        // No non-pinned tabs in same pane, non-pinned tabs in another pane
        let pane1 = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let pane2 = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane1.clone(), SplitDirection::Right, window, cx)
        });
        add_labeled_item(&pane1, "A", false, cx);
        pane1.update_in(cx, |pane, window, cx| {
            pane.pin_tab_at(0, window, cx);
        });
        set_labeled_items(&pane1, ["A*"], cx);
        add_labeled_item(&pane2, "B", false, cx);
        set_labeled_items(&pane2, ["B"], cx);

        // Close the active item while the workspace entity is already being
        // updated. This used to double-lease the workspace and panic, because
        // `close_active_item` synchronously reached back into the workspace to
        // find an unpinned tab in another pane.
        workspace.update_in(cx, |_workspace, window, cx| {
            pane1.update(cx, |pane, cx| {
                pane.close_active_item(
                    &CloseActiveItem {
                        save_intent: None,
                        close_pinned: false,
                    },
                    window,
                    cx,
                )
                .detach();
            });
        });
        cx.run_until_parked();

        // The pinned tab must not be closed, and the non-pinned tab of the
        // other pane should have been activated.
        assert_item_labels(&pane1, ["A*!"], cx);
        assert_item_labels(&pane2, ["B*"], cx);
    }

    #[gpui::test]
    async fn ensure_item_closing_actions_do_not_panic_when_no_items_exist(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        assert_item_labels(&pane, [], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.close_active_item(
                &CloseActiveItem {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        pane.update_in(cx, |pane, window, cx| {
            pane.close_other_items(
                &CloseOtherItems {
                    save_intent: None,
                    close_pinned: false,
                },
                None,
                window,
                cx,
            )
        })
        .await
        .unwrap();

        pane.update_in(cx, |pane, window, cx| {
            pane.close_all_items(
                &CloseAllItems {
                    save_intent: None,
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        pane.update_in(cx, |pane, window, cx| {
            pane.close_clean_items(
                &CloseCleanItems {
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        pane.update_in(cx, |pane, window, cx| {
            pane.close_items_to_the_right_by_id(
                None,
                &CloseItemsToTheRight {
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();

        pane.update_in(cx, |pane, window, cx| {
            pane.close_items_to_the_left_by_id(
                None,
                &CloseItemsToTheLeft {
                    close_pinned: false,
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
    }

    #[gpui::test]
    async fn test_item_swapping_actions(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        assert_item_labels(&pane, [], cx);

        // Test that these actions do not panic
        pane.update_in(cx, |pane, window, cx| {
            pane.swap_item_right(&Default::default(), window, cx);
        });

        pane.update_in(cx, |pane, window, cx| {
            pane.swap_item_left(&Default::default(), window, cx);
        });

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.swap_item_right(&Default::default(), window, cx);
        });
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.swap_item_left(&Default::default(), window, cx);
        });
        assert_item_labels(&pane, ["A", "C*", "B"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.swap_item_left(&Default::default(), window, cx);
        });
        assert_item_labels(&pane, ["C*", "A", "B"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.swap_item_left(&Default::default(), window, cx);
        });
        assert_item_labels(&pane, ["C*", "A", "B"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.swap_item_right(&Default::default(), window, cx);
        });
        assert_item_labels(&pane, ["A", "C*", "B"], cx);
    }

    #[gpui::test]
    async fn test_split_empty(cx: &mut TestAppContext) {
        for split_direction in SplitDirection::all() {
            test_single_pane_split(["A"], split_direction, SplitMode::EmptyPane, cx).await;
        }
    }

    #[gpui::test]
    async fn test_split_clone(cx: &mut TestAppContext) {
        for split_direction in SplitDirection::all() {
            test_single_pane_split(["A"], split_direction, SplitMode::ClonePane, cx).await;
        }
    }

    #[gpui::test]
    async fn test_split_move_right_on_single_pane(cx: &mut TestAppContext) {
        test_single_pane_split(["A"], SplitDirection::Right, SplitMode::MovePane, cx).await;
    }

    #[gpui::test]
    async fn test_split_move(cx: &mut TestAppContext) {
        for split_direction in SplitDirection::all() {
            test_single_pane_split(["A", "B"], split_direction, SplitMode::MovePane, cx).await;
        }
    }

    #[gpui::test]
    async fn test_reopening_closed_item_after_unpreview(cx: &mut TestAppContext) {
        init_test(cx);

        cx.update_global::<SettingsStore, ()>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.preview_tabs.get_or_insert_default().enabled = Some(true);
            });
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        // Add an item as preview
        let item = cx.update(|window, cx| {
            let item = Box::new(cx.new(|cx| TestItem::new(cx).with_label("A")));
            Pane::add_item(&pane, item.clone(), true, true, None, window, cx);
            pane.update(cx, |pane, cx| {
                pane.set_preview_item_id(Some(item.item_id()), cx)
            });
            item
        });

        // Verify item is preview
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.preview_item_id(), Some(item.item_id()));
        });

        // Unpreview the item
        pane.update_in(cx, |pane, _window, _cx| {
            pane.unpreview_item_if_preview(item.item_id());
        });

        // Verify item is no longer preview
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.preview_item_id(), None);
        });

        // Close the item
        pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item.item_id(), SaveIntent::Skip, window, cx)
                .detach_and_log_err(cx);
        });

        cx.run_until_parked();

        // The item should be in the closed_stack and reopenable
        let has_closed_items = pane.read_with(cx, |pane, _| {
            !pane.nav_history.0.lock().closed_stack.is_empty()
        });
        assert!(
            has_closed_items,
            "closed item should be in closed_stack and reopenable"
        );
    }

    #[gpui::test]
    async fn test_activate_item_with_wrap_around(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        add_labeled_item(&pane, "A", false, cx);
        add_labeled_item(&pane, "B", false, cx);
        add_labeled_item(&pane, "C", false, cx);
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_next_item(&ActivateNextItem { wrap_around: false }, window, cx);
        });
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_next_item(&ActivateNextItem::default(), window, cx);
        });
        assert_item_labels(&pane, ["A*", "B", "C"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_previous_item(&ActivatePreviousItem { wrap_around: false }, window, cx);
        });
        assert_item_labels(&pane, ["A*", "B", "C"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_previous_item(&ActivatePreviousItem::default(), window, cx);
        });
        assert_item_labels(&pane, ["A", "B", "C*"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_previous_item(&ActivatePreviousItem { wrap_around: false }, window, cx);
        });
        assert_item_labels(&pane, ["A", "B*", "C"], cx);

        pane.update_in(cx, |pane, window, cx| {
            pane.activate_next_item(&ActivateNextItem { wrap_around: false }, window, cx);
        });
        assert_item_labels(&pane, ["A", "B", "C*"], cx);
    }

    #[gpui::test]
    async fn test_save_intents_are_noops_for_read_only_items(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let item = cx.update(|window, cx| {
            let item = cx.new(|cx| {
                TestItem::new(cx)
                    .with_dirty(true)
                    .with_capability(Capability::ReadOnly)
                    .with_project_items(&[TestProjectItem::new(1, "read_only.txt", cx)])
            });
            Pane::add_item(&pane, Box::new(item.clone()), true, true, None, window, cx);
            item
        });

        for save_intent in [
            SaveIntent::Save,
            SaveIntent::FormatAndSave,
            SaveIntent::SaveWithoutFormat,
        ] {
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.save_active_item(save_intent, window, cx)
                })
                .await
                .unwrap();
        }

        item.read_with(cx, |item, _| {
            assert_eq!(item.save_count, 0);
            assert_eq!(item.save_as_count, 0);
        });
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(LoadThemes::JustBase, cx);
        });
    }

    fn set_max_tabs(cx: &mut TestAppContext, value: Option<usize>) {
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.max_tabs = value.map(|v| NonZero::new(v).unwrap())
            });
        });
    }

    fn set_pinned_tabs_separate_row(cx: &mut TestAppContext, enabled: bool) {
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .tab_bar
                    .get_or_insert_default()
                    .show_pinned_tabs_in_separate_row = Some(enabled);
            });
        });
    }

    fn add_labeled_item(
        pane: &Entity<Pane>,
        label: &str,
        is_dirty: bool,
        cx: &mut VisualTestContext,
    ) -> Box<Entity<TestItem>> {
        cx.update(|window, cx| {
            let labeled_item =
                Box::new(cx.new(|cx| TestItem::new(cx).with_label(label).with_dirty(is_dirty)));
            Pane::add_item(pane, labeled_item.clone(), false, false, None, window, cx);
            labeled_item
        })
    }

    fn set_labeled_items<const COUNT: usize>(
        pane: &Entity<Pane>,
        labels: [&str; COUNT],
        cx: &mut VisualTestContext,
    ) -> [Box<Entity<TestItem>>; COUNT] {
        cx.update(|window, cx| {
            pane.update(cx, |pane, _| pane.items.clear());
            let mut active_item_index = 0;

            let mut index = 0;
            let items = labels.map(|mut label| {
                if label.ends_with('*') {
                    label = label.trim_end_matches('*');
                    active_item_index = index;
                }

                let labeled_item = Box::new(cx.new(|cx| TestItem::new(cx).with_label(label)));
                Pane::add_item(pane, labeled_item.clone(), false, false, None, window, cx);
                index += 1;
                labeled_item
            });

            pane.update(cx, |pane, cx| {
                pane.activate_item(active_item_index, false, false, window, cx)
            });

            items
        })
    }

    // Assert the item label, with the active item label suffixed with a '*'
    #[track_caller]
    fn assert_item_labels<const COUNT: usize>(
        pane: &Entity<Pane>,
        expected_states: [&str; COUNT],
        cx: &mut VisualTestContext,
    ) {
        let actual_states = pane.update(cx, |pane, cx| {
            pane.items
                .iter()
                .enumerate()
                .map(|(ix, item)| {
                    let mut state = item
                        .to_any_view()
                        .downcast::<TestItem>()
                        .unwrap()
                        .read(cx)
                        .label
                        .clone();
                    if ix == pane.active_item_index {
                        state.push('*');
                    }
                    if item.is_dirty(cx) {
                        state.push('^');
                    }
                    if pane.is_tab_pinned(ix) {
                        state.push('!');
                    }
                    state
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            actual_states, expected_states,
            "pane items do not match expectation"
        );
    }

    // Assert the item label, with the active item label expected active index
    #[track_caller]
    fn assert_item_labels_active_index(
        pane: &Entity<Pane>,
        expected_states: &[&str],
        expected_active_idx: usize,
        cx: &mut VisualTestContext,
    ) {
        let actual_states = pane.update(cx, |pane, cx| {
            pane.items
                .iter()
                .enumerate()
                .map(|(ix, item)| {
                    let mut state = item
                        .to_any_view()
                        .downcast::<TestItem>()
                        .unwrap()
                        .read(cx)
                        .label
                        .clone();
                    if ix == pane.active_item_index {
                        assert_eq!(ix, expected_active_idx);
                    }
                    if item.is_dirty(cx) {
                        state.push('^');
                    }
                    if pane.is_tab_pinned(ix) {
                        state.push('!');
                    }
                    state
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            actual_states, expected_states,
            "pane items do not match expectation"
        );
    }

    #[track_caller]
    fn assert_pane_ids_on_axis<const COUNT: usize>(
        workspace: &Entity<Workspace>,
        expected_ids: [&EntityId; COUNT],
        expected_axis: Axis,
        cx: &mut VisualTestContext,
    ) {
        workspace.read_with(cx, |workspace, _| match &workspace.center.root {
            Member::Axis(axis) => {
                assert_eq!(axis.axis, expected_axis);
                assert_eq!(axis.members.len(), expected_ids.len());
                assert!(
                    zip(expected_ids, &axis.members).all(|(e, a)| {
                        if let Member::Pane(p) = a {
                            p.entity_id() == *e
                        } else {
                            false
                        }
                    }),
                    "pane ids do not match expectation: {expected_ids:?} != {actual_ids:?}",
                    actual_ids = axis.members
                );
            }
            Member::Pane(_) => panic!("expected axis"),
        });
    }

    async fn test_single_pane_split<const COUNT: usize>(
        pane_labels: [&str; COUNT],
        direction: SplitDirection,
        operation: SplitMode,
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let mut pane_before =
            workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        for label in pane_labels {
            add_labeled_item(&pane_before, label, false, cx);
        }
        pane_before.update_in(cx, |pane, window, cx| {
            pane.split(direction, operation, window, cx)
        });
        cx.executor().run_until_parked();
        let pane_after = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let num_labels = pane_labels.len();
        let last_as_active = format!("{}*", String::from(pane_labels[num_labels - 1]));

        // check labels for all split operations
        match operation {
            SplitMode::EmptyPane => {
                assert_item_labels_active_index(&pane_before, &pane_labels, num_labels - 1, cx);
                assert_item_labels(&pane_after, [], cx);
            }
            SplitMode::ClonePane => {
                assert_item_labels_active_index(&pane_before, &pane_labels, num_labels - 1, cx);
                assert_item_labels(&pane_after, [&last_as_active], cx);
            }
            SplitMode::MovePane => {
                let head = &pane_labels[..(num_labels - 1)];
                if num_labels == 1 {
                    // We special-case this behavior and actually execute an empty pane command
                    // followed by a refocus of the old pane for this case.
                    pane_before = workspace.read_with(cx, |workspace, _cx| {
                        workspace
                            .panes()
                            .into_iter()
                            .find(|pane| *pane != &pane_after)
                            .unwrap()
                            .clone()
                    });
                };

                assert_item_labels_active_index(
                    &pane_before,
                    &head,
                    head.len().saturating_sub(1),
                    cx,
                );
                assert_item_labels(&pane_after, [&last_as_active], cx);
                pane_after.update_in(cx, |pane, window, cx| {
                    window.focused(cx).is_some_and(|focus_handle| {
                        focus_handle == pane.active_item().unwrap().item_focus_handle(cx)
                    })
                });
            }
        }

        // expected axis depends on split direction
        let expected_axis = match direction {
            SplitDirection::Right | SplitDirection::Left => Axis::Horizontal,
            SplitDirection::Up | SplitDirection::Down => Axis::Vertical,
        };

        // expected ids depends on split direction
        let expected_ids = match direction {
            SplitDirection::Right | SplitDirection::Down => {
                [&pane_before.entity_id(), &pane_after.entity_id()]
            }
            SplitDirection::Left | SplitDirection::Up => {
                [&pane_after.entity_id(), &pane_before.entity_id()]
            }
        };

        // check pane axes for all operations
        match operation {
            SplitMode::EmptyPane | SplitMode::ClonePane => {
                assert_pane_ids_on_axis(&workspace, expected_ids, expected_axis, cx);
            }
            SplitMode::MovePane => {
                assert_pane_ids_on_axis(&workspace, expected_ids, expected_axis, cx);
            }
        }
    }

    #[test]
    fn test_dirty_message_for_escapes_markdown_in_path() {
        let project_path = ProjectPath {
            worktree_id: WorktreeId::from_usize(0),
            path: util::rel_path::rel_path("dir/__init__.py").into(),
        };
        assert_eq!(
            dirty_message_for(Some(project_path), PathStyle::Unix),
            "`dir/__init__.py` contains unsaved edits. Do you want to save it?"
        );
        assert_eq!(
            dirty_message_for(None, PathStyle::Unix),
            "This buffer contains unsaved edits. Do you want to save it?"
        );
    }

    mod property_test {
        use super::*;
        use proptest::prelude::*;
        use serde_json::json;
        use std::{collections::HashSet, sync::Arc};
        use util::{
            path,
            rel_path::{RelPath, rel_path},
        };

        struct TestFileItem {
            project_path: ProjectPath,
        }

        impl project::ProjectItem for TestFileItem {
            fn try_open(
                _project: &Entity<Project>,
                path: &ProjectPath,
                cx: &mut App,
            ) -> Option<Task<anyhow::Result<Entity<Self>>>> {
                let project_path = path.clone();
                Some(cx.spawn(async move |cx| Ok(cx.new(|_| Self { project_path }))))
            }

            fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
                None
            }

            fn project_path(&self, _: &App) -> Option<ProjectPath> {
                Some(self.project_path.clone())
            }

            fn is_dirty(&self) -> bool {
                false
            }
        }

        struct TestItemView {
            focus_handle: FocusHandle,
            project_item: Entity<TestFileItem>,
            nav_history: Option<ItemNavHistory>,
        }

        impl EventEmitter<()> for TestItemView {}

        impl Focusable for TestItemView {
            fn focus_handle(&self, _cx: &App) -> FocusHandle {
                self.focus_handle.clone()
            }
        }

        impl Render for TestItemView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                gpui::Empty
            }
        }

        impl Item for TestItemView {
            type Event = ();

            fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
                "".into()
            }

            fn for_each_project_item(
                &self,
                cx: &App,
                f: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
            ) {
                f(self.project_item.entity_id(), self.project_item.read(cx))
            }

            fn buffer_kind(&self, _: &App) -> ItemBufferKind {
                ItemBufferKind::Singleton
            }

            fn set_nav_history(
                &mut self,
                history: ItemNavHistory,
                _window: &mut Window,
                _: &mut Context<Self>,
            ) {
                self.nav_history = Some(history);
            }

            fn deactivated(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
                if let Some(nav_history) = self.nav_history.as_mut() {
                    nav_history.push::<()>(None, None, cx);
                }
            }
        }

        impl crate::ProjectItem for TestItemView {
            type Item = TestFileItem;

            fn for_project_item(
                _project: Entity<Project>,
                _pane: Option<&Pane>,
                item: Entity<Self::Item>,
                _: &mut Window,
                cx: &mut Context<Self>,
            ) -> Self
            where
                Self: Sized,
            {
                Self {
                    focus_handle: cx.focus_handle(),
                    project_item: item,
                    nav_history: None,
                }
            }
        }

        fn arbitrary_path() -> impl Strategy<Value = Arc<RelPath>> {
            prop_oneof![
                Just(rel_path("1.txt").into()),
                Just(rel_path("2.js").into()),
                Just(rel_path("3.rs").into()),
            ]
        }

        #[derive(Debug, Clone, proptest_derive::Arbitrary)]
        enum Operation {
            Open {
                #[proptest(strategy = "arbitrary_path()")]
                path: Arc<RelPath>,
                allow_preview: bool,
            },
            GoBack,
            GoForward,
        }

        struct Oracle {
            /// The active item's path, if known.
            current: Option<Arc<RelPath>>,
            /// The path that the back button would navigate to, if known.
            previous: Option<Arc<RelPath>>,
            /// The path that the forward button would navigate to, if known.
            next: Option<Arc<RelPath>>,
        }

        impl Oracle {
            fn new() -> Self {
                Self {
                    current: None,
                    previous: None,
                    next: None,
                }
            }

            fn apply(&mut self, operation: Operation) {
                match operation {
                    Operation::Open { path, .. } => {
                        if self.current.as_ref() != Some(&path) {
                            self.previous = self.current.replace(path);
                            self.next = None;
                        }
                    }
                    Operation::GoBack => {
                        if let Some(previous) = self.previous.take() {
                            self.next = self.current.replace(previous);
                        } else {
                            // `previous` isn't set, so backward navigation may not have been
                            // possible, hence we don't know which item a following forward
                            // navigation will lead to
                            self.next = None;
                            self.current = None;
                        }
                    }
                    Operation::GoForward => {
                        if let Some(next) = self.next.take() {
                            self.previous = self.current.replace(next);
                        } else {
                            self.previous = None;
                            self.current = None;
                        }
                    }
                }
            }
        }

        struct PaneHarness {
            cx: VisualTestContext,
            workspace: Entity<Workspace>,
            pane: Entity<Pane>,
            worktree_id: WorktreeId,
        }

        impl PaneHarness {
            async fn new(cx: &mut TestAppContext) -> Self {
                init_test(cx);
                cx.update(|cx| crate::register_project_item::<TestItemView>(cx));

                let fs = FakeFs::new(cx.executor());
                fs.insert_tree(
                    path!("/root"),
                    json!({
                        "1.txt": "one",
                        "2.js": "two",
                        "3.rs": "three",
                    }),
                )
                .await;
                let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
                let worktree_id = project.update(cx, |project, cx| {
                    project.worktrees(cx).next().unwrap().read(cx).id()
                });
                let window = cx.add_window(|window, cx| Workspace::test_new(project, window, cx));
                let workspace = window.root(cx).unwrap();
                let cx = VisualTestContext::from_window(*window, cx);
                let pane = workspace.read_with(&cx, |workspace, _| workspace.active_pane().clone());

                Self {
                    cx,
                    workspace,
                    pane,
                    worktree_id,
                }
            }

            async fn apply(&mut self, operation: Operation) {
                match operation {
                    Operation::Open {
                        path,
                        allow_preview,
                    } => {
                        self.workspace
                            .update_in(&mut self.cx, |workspace, window, cx| {
                                workspace.open_path_preview(
                                    ProjectPath {
                                        worktree_id: self.worktree_id,
                                        path,
                                    },
                                    None,
                                    true,
                                    allow_preview,
                                    true,
                                    window,
                                    cx,
                                )
                            })
                            .await
                            .unwrap();
                    }
                    Operation::GoBack => {
                        self.workspace
                            .update_in(&mut self.cx, |workspace, window, cx| {
                                workspace.go_back(self.pane.downgrade(), window, cx)
                            })
                            .await
                            .unwrap();
                    }
                    Operation::GoForward => {
                        self.workspace
                            .update_in(&mut self.cx, |workspace, window, cx| {
                                workspace.go_forward(self.pane.downgrade(), window, cx)
                            })
                            .await
                            .unwrap();
                    }
                }
            }

            fn check_invariants(&self, expected_path: &Option<Arc<RelPath>>) {
                self.pane.read_with(&self.cx, |pane, cx| {
                    let open_paths = pane
                        .items()
                        .map(|item| item.project_path(cx).unwrap())
                        .collect::<Vec<_>>();
                    let active_path = pane
                        .active_item()
                        .map(|item| item.project_path(cx).unwrap());
                    let preview_path = pane
                        .preview_item()
                        .map(|item| item.project_path(cx).unwrap());

                    let unique_paths = open_paths.iter().collect::<HashSet<_>>();
                    assert_eq!(
                        unique_paths.len(),
                        open_paths.len(),
                        "pane should not contain duplicate open paths"
                    );

                    assert_eq!(
                        active_path.is_none(),
                        open_paths.is_empty(),
                        "pane should have an active item iff it has open paths"
                    );
                    assert!(
                        active_path
                            .as_ref()
                            .is_none_or(|path| open_paths.contains(path)),
                        "active path should be open"
                    );
                    assert!(
                        preview_path
                            .as_ref()
                            .is_none_or(|path| open_paths.contains(path)),
                        "preview path should be open"
                    );

                    if let Some(expected_active_path) = expected_path {
                        assert_eq!(
                            &active_path.as_ref().unwrap().path,
                            expected_active_path,
                            "active path should match the oracle"
                        );
                    }
                });
            }
        }

        #[gpui::property_test]
        async fn single_pane_navigation(
            #[strategy = proptest::collection::vec(any::<Operation>(), 1..32)] operations: Vec<
                Operation,
            >,
            cx: &mut TestAppContext,
        ) {
            let mut harness = PaneHarness::new(cx).await;
            let mut oracle = Oracle::new();

            for operation in operations {
                oracle.apply(operation.clone());
                harness.apply(operation).await;
                harness.check_invariants(&oracle.current);
            }
        }
    }
}
