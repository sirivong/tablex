//! Aggregate tab (`query_mode = "mongoAggregate"`): a Compass-style pipeline
//! builder with a Text editor and a Stages editor over one
//! [`AggregateDraft`](crate::aggregate::AggregateDraft) kept on the tab.
//!
//! Layout of the code:
//! * `mod.rs`: UI state, edit handlers and the debounced preview pipeline;
//! * `run.rs`: Run (full result in the normal Mongo grid), Explain, cancel, the
//!   `$out` / `$merge` confirmation, Export Code / Data;
//! * `saved.rs`: saved pipelines (storage, dialogs, sidebar group);
//! * `view.rs`: rendering.
//!
//! Preview rules (performance): edits only bump a generation counter and
//! re-arm one 400 ms timer; the previous in-flight requests are cancelled
//! (driver `operation.cancel`) and anything that still arrives for an old
//! generation is dropped. At most [`MAX_PARALLEL_PREVIEWS`] requests run at
//! once, only for the visible output (Text: one; Stages: expanded stages).
//! A preview page is decoded once into `serde_json` and released at once, so
//! previews never hold driver page-cache slots, and the tree rows are
//! flattened when the data or the expansion changes, never per frame.
use super::connection_ui::ResultConnectionState;
use super::*;
use crate::aggregate::{AggregateDraft, EditorMode, PreviewDocs, PREVIEW_DEBOUNCE_MS};
use crate::mongo_aggregate as engine;
use crate::mongo_result::{flatten_tree, MongoTreeRow};
use gpui::Subscription;
use gpui_component::input::InputEvent;
use gpui_component::searchable_list::SearchableListItem;
use gpui_component::select::{SearchableVec, SelectEvent, SelectState};
use std::collections::VecDeque;

pub(super) mod run;
pub(super) mod saved;
pub(super) mod stage_output;
pub(super) mod view;

/// Concurrent preview requests per tab.
const MAX_PARALLEL_PREVIEWS: usize = 2;
/// Label of the Select entry that lets a stage use any operator name.
pub(super) const CUSTOM_OPERATOR: &str = "Custom…";

#[derive(Clone, Debug, PartialEq)]
pub(super) enum PreviewStatus {
    Idle,
    Loading,
    Ready,
    /// The pipeline (or an option) does not parse; nothing was requested.
    Invalid,
    Failed(String),
}

/// Most field names a sample offers to the completion menu.
const MAX_SAMPLE_FIELDS: usize = 200;

/// Output of one preview request plus its tree state.
pub(super) struct PreviewSlot {
    pub(super) status: PreviewStatus,
    pub(super) docs: Arc<PreviewDocs>,
    pub(super) rows: Arc<Vec<MongoTreeRow>>,
    pub(super) expanded: HashSet<String>,
    /// Top-level field names of the sample (first seen first), read once when it arrives;
    /// what the completion menu offers after this stage.
    pub(super) fields: Arc<Vec<String>>,
    /// Bumped whenever `docs` changes (cache key of the JSON viewer).
    pub(super) revision: u64,
    pub(super) elapsed_ms: Option<u64>,
    /// The draft revision the documents answer.
    answers: Option<u64>,
    /// The input limit of the request, when the driver says it may have left documents out. A driver
    /// that does not know the limit never says so.
    pub(super) limited: Option<u64>,
    /// The JSON view of the sample (made when that view is shown, see `stage_output`).
    pub(super) json: Option<results::json_view::JsonViewer>,
    /// The Table view of the sample (made when that view is shown).
    pub(super) table: Option<stage_output::SampleTableView>,
    /// The scroll position of the List view (a stage card's list sits in the scrolling stage list).
    pub(super) list_scroll: gpui::UniformListScrollHandle,
}

impl PreviewSlot {
    fn new() -> Self {
        Self {
            status: PreviewStatus::Idle,
            docs: Arc::new(PreviewDocs { docs: Vec::new() }),
            rows: Arc::new(Vec::new()),
            expanded: HashSet::new(),
            fields: Arc::new(Vec::new()),
            revision: 0,
            elapsed_ms: None,
            answers: None,
            limited: None,
            json: None,
            table: None,
            list_scroll: gpui::UniformListScrollHandle::new(),
        }
    }

    fn set_docs(&mut self, docs: PreviewDocs, elapsed_ms: Option<u64>) {
        self.fields = Arc::new(sample_fields(&docs));
        self.docs = Arc::new(docs);
        self.status = PreviewStatus::Ready;
        self.revision += 1;
        self.elapsed_ms = elapsed_ms;
        // The first document opens so the preview shows content at once.
        self.expanded = HashSet::from(["/0".to_string()]);
        self.rebuild_rows();
    }

    fn rebuild_rows(&mut self) {
        self.rows = Arc::new(flatten_tree(&self.docs.as_array(), &self.expanded));
    }

    pub(super) fn toggle(&mut self, path: &str) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_string());
        }
        self.rebuild_rows();
    }
}

/// Top-level field names of a sample, first seen first, capped.
fn sample_fields(docs: &PreviewDocs) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut fields = Vec::new();
    for doc in &docs.docs {
        let Some(object) = doc.as_object() else { continue };
        for key in object.keys() {
            if fields.len() < MAX_SAMPLE_FIELDS && seen.insert(key.as_str()) {
                fields.push(key.clone());
            }
        }
    }
    fields
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum SlotKey {
    Main,
    Stage(u64),
    /// The collection's own sample: the input of the first stage (focus mode).
    Input,
}

/// What the one output pane of the Text editor shows (see `aggregate_shares_output`). Kept for the session only.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum OutputPane {
    #[default]
    Preview,
    Results,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum PreviewView {
    #[default]
    Tree,
    Json,
}

struct PreviewJob {
    key: SlotKey,
    payload: serde_json::Value,
    /// The pipeline of the request is empty: its sample is the collection's own.
    raw: bool,
}

struct RunningJob {
    key: SlotKey,
    raw: bool,
    /// The `preview_input_limit` sent with the request.
    input_limit: u64,
    generation: u64,
    started: Instant,
    operation: Option<DriverQueryOperation>,
    /// Cancelled by a newer generation but not finished yet: it keeps its
    /// slot (the server is still winding it down) until its answer arrives.
    cancelled: bool,
}

/// One entry of the operator Select: the stage operator and a one-line description of what it does.
#[derive(Clone)]
pub(super) struct OperatorItem {
    name: String,
    summary: gpui::SharedString,
}

impl SearchableListItem for OperatorItem {
    type Value = String;

    fn title(&self) -> gpui::SharedString {
        self.name.clone().into()
    }

    fn value(&self) -> &String {
        &self.name
    }

    /// The search box finds an operator by its name or by what the description says.
    fn matches(&self, query: &str) -> bool {
        let query = query.to_lowercase();
        self.name.to_lowercase().contains(&query) || self.summary.to_lowercase().contains(&query)
    }

    fn render(&self, _: &mut Window, _: &mut gpui::App) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .child(div().w(px(112.0)).flex_shrink_0().child(self.name.clone()))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(self.summary.clone()),
            )
    }
}

type OperatorSelect = gpui::Entity<SelectState<SearchableVec<OperatorItem>>>;

/// Editors of one stage card. Created lazily, dropped with the stage.
pub(super) struct StageEditors {
    pub(super) body: gpui::Entity<EditorState>,
    pub(super) operator: OperatorSelect,
    pub(super) custom: gpui::Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// Inputs of the Options popover.
pub(super) struct OptionInputs {
    pub(super) sample: gpui::Entity<InputState>,
    pub(super) max_time: gpui::Entity<InputState>,
    pub(super) collation: gpui::Entity<InputState>,
    pub(super) input_limit: gpui::Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
pub(super) struct TabUi {
    pub(super) text_editor: Option<gpui::Entity<EditorState>>,
    text_subscription: Option<Subscription>,
    pub(super) stages: HashMap<u64, StageEditors>,
    pub(super) main: Option<PreviewSlot>,
    pub(super) input: Option<PreviewSlot>,
    pub(super) stage_previews: HashMap<u64, PreviewSlot>,
    /// Stages whose preview is collapsed (the default is expanded).
    pub(super) collapsed: HashSet<u64>,
    /// The stage shown full size (focus mode); only it and its input are previewed then.
    pub(super) focus: Option<u64>,
    /// What focus mode keeps the keyboard focus on (so Escape reaches it), and whether it still has to take it.
    pub(super) focus_handle: Option<gpui::FocusHandle>,
    pub(super) focus_pending: bool,
    /// The painted width of the stage list, from which a card puts its editor beside its output or above it.
    pub(super) stages_width: std::rc::Rc<std::cell::Cell<f32>>,
    /// The stage list's scroll position, and the wheel gesture over it.
    pub(super) stages_scroll: gpui::ScrollHandle,
    pub(super) stages_gesture: std::rc::Rc<stage_output::StageGesture>,
    /// Field names of the collection itself (the sample of the first preview of an empty pipeline).
    pub(super) collection_fields: Option<Arc<Vec<String>>>,
    pub(super) json_viewer: Option<results::json_view::JsonViewer>,
    pub(super) preview_view: PreviewView,
    /// The side of the shared output pane: the preview until the first Run.
    pub(super) output: OutputPane,
    /// The Text preview was off screen when the tab last drew (see `sync_aggregate_preview`).
    preview_unseen: bool,
    /// The view each stage's output shows; a stage not in here shows the List.
    pub(super) stage_views: HashMap<u64, view::AggregateResultView>,
    /// Where the stage cards show their outputs (all cards of the tab), and the place to go back to when the
    /// window of the outputs closes (see `stage_output`).
    pub(super) stage_place: stage_output::StagePlace,
    pub(super) stage_return: stage_output::StagePlace,
    /// The stage last clicked or edited: the one the window of the outputs shows.
    pub(super) selected_stage: Option<u64>,
    pub(super) generation: u64,
    debounce: Option<Task<()>>,
    queue: VecDeque<PreviewJob>,
    running: HashMap<u64, RunningJob>,
    next_job: u64,
    pub(super) options_open: bool,
    /// The painted width of the header, from which it decides what to show (`view::AggHeaderFit`).
    pub(super) header_width: std::rc::Rc<std::cell::Cell<f32>>,
    pub(super) option_inputs: Option<OptionInputs>,
    /// Validation message of the Options popover.
    pub(super) options_error: Option<String>,
    /// One-line message in the header (copied, saved, ...).
    pub(super) notice: Option<String>,
    /// The first preview of a tab is scheduled when it first renders.
    started: bool,
    /// Error-log entry of the last failed preview and its repeat count then: cleared once a preview succeeds
    /// (see `clear_preview_alert`).
    preview_failure: Option<(u64, u32)>,
    /// Last text pushed into / read from the text editor, so an echoed
    /// `Change` event after a programmatic `set_value` is ignored.
    pub(super) explain: Option<run::ExplainUi>,
    pub(super) next_explain: u64,
    /// Elapsed time of the last full Run.
    pub(super) run_ms: Option<u64>,
    /// Cached analysis of the draft (check, edit-safety, final write) for the
    /// revision it was computed at; refreshed by [`AppRoot::ensure_aggregate_derived`].
    pub(super) derived: Option<crate::aggregate::Derived>,
    /// An Export Data request is running (and the operation to cancel).
    pub(super) exporting: bool,
    pub(super) export_operation: Option<DriverQueryOperation>,
}

impl TabUi {
    /// Previews were asked for and nothing is going to answer them: there was no session for them, or it
    /// went before they were answered.
    fn unanswered(&self) -> bool {
        self.debounce.is_none()
            && self.queue.is_empty()
            && self.running.values().all(|job| job.cancelled)
            && self.main.iter().chain(&self.input).chain(self.stage_previews.values()).any(|slot| slot.status == PreviewStatus::Loading)
    }

    pub(super) fn slot(&self, key: SlotKey) -> Option<&PreviewSlot> {
        match key {
            SlotKey::Main => self.main.as_ref(),
            SlotKey::Stage(id) => self.stage_previews.get(&id),
            SlotKey::Input => self.input.as_ref(),
        }
    }

    fn slot_mut(&mut self, key: SlotKey) -> &mut PreviewSlot {
        match key {
            SlotKey::Main => self.main.get_or_insert_with(PreviewSlot::new),
            SlotKey::Stage(id) => self
                .stage_previews
                .entry(id)
                .or_insert_with(PreviewSlot::new),
            SlotKey::Input => self.input.get_or_insert_with(PreviewSlot::new),
        }
    }
}

#[derive(Default)]
pub(super) struct AggregateUi {
    tabs: HashMap<u64, TabUi>,
    /// Previews answer "cancelled" this late, as a server does whose session goes meanwhile: tests
    /// without a server keep a request in flight with it.
    #[cfg(test)]
    pub(in crate::app) answer_late: Option<Duration>,
}

impl AggregateUi {
    pub(super) fn tab(&self, tab_id: u64) -> Option<&TabUi> {
        self.tabs.get(&tab_id)
    }

    pub(super) fn tab_mut(&mut self, tab_id: u64) -> &mut TabUi {
        self.tabs.entry(tab_id).or_default()
    }

    #[cfg(test)]
    pub(super) fn explain_state(&self, tab_id: u64) -> Option<(u64, bool)> {
        self.tabs
            .get(&tab_id)
            .and_then(|ui| ui.explain.as_ref())
            .map(|explain| (explain.id(), explain.in_flight()))
    }

    #[cfg(test)]
    pub(super) fn running_count(&self, tab_id: u64) -> usize {
        self.tabs.get(&tab_id).map_or(0, |ui| ui.running.len())
    }
}

/// `(body editor, operator Select, custom operator input)` of a stage card.
pub(super) type StageEditorHandles = (gpui::Entity<EditorState>, OperatorSelect, gpui::Entity<InputState>);

/// What a stage operator does, in one line.
fn operator_summary(operator: &str) -> String {
    match operator {
        "$match" => t!("aggregate.op_match"),
        "$group" => t!("aggregate.op_group"),
        "$project" => t!("aggregate.op_project"),
        "$sort" => t!("aggregate.op_sort"),
        "$limit" => t!("aggregate.op_limit"),
        "$skip" => t!("aggregate.op_skip"),
        "$unwind" => t!("aggregate.op_unwind"),
        "$lookup" => t!("aggregate.op_lookup"),
        "$addFields" => t!("aggregate.op_addfields"),
        "$set" => t!("aggregate.op_set"),
        "$unset" => t!("aggregate.op_unset"),
        "$count" => t!("aggregate.op_count"),
        "$sample" => t!("aggregate.op_sample"),
        "$replaceRoot" => t!("aggregate.op_replaceroot"),
        "$replaceWith" => t!("aggregate.op_replacewith"),
        "$sortByCount" => t!("aggregate.op_sortbycount"),
        "$bucket" => t!("aggregate.op_bucket"),
        "$bucketAuto" => t!("aggregate.op_bucketauto"),
        "$facet" => t!("aggregate.op_facet"),
        "$unionWith" => t!("aggregate.op_unionwith"),
        "$graphLookup" => t!("aggregate.op_graphlookup"),
        "$geoNear" => t!("aggregate.op_geonear"),
        "$redact" => t!("aggregate.op_redact"),
        "$setWindowFields" => t!("aggregate.op_setwindowfields"),
        "$search" => t!("aggregate.op_search"),
        "$merge" => t!("aggregate.op_merge"),
        "$out" => t!("aggregate.op_out"),
        _ => t!("aggregate.op_custom"),
    }
    .into_owned()
}

/// Items of the operator Select: the common stages plus "Custom…", each with its description.
fn operator_items() -> Vec<OperatorItem> {
    crate::aggregate::COMMON_STAGES
        .iter()
        .map(|(name, _)| *name)
        .chain(std::iter::once(CUSTOM_OPERATOR))
        .map(|name| OperatorItem {
            name: name.to_string(),
            summary: operator_summary(name).into(),
        })
        .collect()
}

/// Select value that stands for `operator`.
pub(super) fn operator_choice(operator: &str) -> String {
    if crate::aggregate::COMMON_STAGES
        .iter()
        .any(|(name, _)| *name == operator)
    {
        operator.to_string()
    } else {
        CUSTOM_OPERATOR.to_string()
    }
}

impl AppRoot {
    pub(super) fn aggregate_draft(&self, tab_id: u64) -> Option<&AggregateDraft> {
        self.workspace.tab(tab_id)?.aggregate.as_ref()
    }

    /// The field names the completion menu offers in an aggregation editor, from samples the previews
    /// already hold (nothing is requested): in a stage editor the fields of the documents the previous
    /// enabled stage gives (a `$project` or `$group` before it changes them), or the collection's own for the
    /// first stage; in the Text editor the collection's. `None` while no sample is there.
    pub(super) fn aggregate_completion_fields(&self, tab_id: u64, stage: Option<u64>) -> Option<&[String]> {
        let ui = self.aggregate_ui.tab(tab_id)?;
        let sampled = |key: SlotKey| {
            ui.slot(key)
                .filter(|slot| slot.status == PreviewStatus::Ready)
                .map(|slot| slot.fields.as_slice())
                .filter(|fields| !fields.is_empty())
        };
        let collection = || ui.collection_fields.as_deref().map(Vec::as_slice).filter(|fields| !fields.is_empty());
        let Some(stage) = stage else {
            return collection().or_else(|| sampled(SlotKey::Main));
        };
        let draft = self.aggregate_draft(tab_id)?;
        let at = draft.stage_index(stage)?;
        match draft.stages[..at].iter().rev().find(|stage| stage.enabled) {
            Some(previous) => sampled(SlotKey::Stage(previous.id)).or_else(collection),
            // The first stage gets the collection's documents; until a sample of them is there, what it gives.
            None => collection().or_else(|| sampled(SlotKey::Stage(stage))),
        }
    }

    /// Recomputes the cached analysis when the draft changed (one parse
    /// pass); a no-op comparison otherwise. Call before rendering and after
    /// edits, never inside a loop.
    pub(super) fn ensure_aggregate_derived(&mut self, tab_id: u64) {
        let Some(draft) = self.workspace.tab(tab_id).and_then(|tab| tab.aggregate.as_ref()) else {
            return;
        };
        let ui = self.aggregate_ui.tabs.entry(tab_id).or_default();
        if ui.derived.as_ref().is_some_and(|derived| derived.revision == draft.revision) {
            return;
        }
        ui.derived = Some(draft.derive());
    }

    /// The cached analysis (see [`Self::ensure_aggregate_derived`]).
    pub(super) fn aggregate_derived(&self, tab_id: u64) -> Option<&crate::aggregate::Derived> {
        self.aggregate_ui.tab(tab_id)?.derived.as_ref()
    }

    pub(super) fn aggregate_draft_mut(&mut self, tab_id: u64) -> Option<&mut AggregateDraft> {
        self.workspace.tab_mut(tab_id)?.aggregate.as_mut()
    }

    /// Removes everything the Aggregate UI holds for a closed tab and
    /// cancels its in-flight requests.
    pub(super) fn aggregate_tab_removed(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(mut ui) = self.aggregate_ui.tabs.remove(&tab_id) {
            ui.debounce = None;
            for (_, job) in ui.running.drain() {
                if let Some(operation) = job.operation {
                    drivers::cancel_driver_operation(operation, cx);
                }
            }
            if let Some(explain) = ui.explain.take() {
                run::cancel_explain(explain, cx);
            }
            if let Some(operation) = ui.export_operation.take() {
                drivers::cancel_driver_operation(operation, cx);
            }
        }
    }

    // ---- opening ------------------------------------------------------------

    /// Opens a new Aggregate tab (sidebar menu "New Aggregation", Create New).
    pub(super) fn open_aggregate_tab(
        &mut self,
        connection: &str,
        database: &str,
        collection: &str,
        draft: AggregateDraft,
        cx: &mut Context<Self>,
    ) -> u64 {
        let tab_id = self
            .workspace
            .open_aggregate_tab(connection, database, collection, draft);
        cx.notify();
        tab_id
    }

    // ---- editors ------------------------------------------------------------

    /// Text editor of a tab, created on first use.
    pub(super) fn aggregate_text_editor(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Entity<EditorState> {
        if let Some(editor) = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.text_editor.clone())
        {
            return editor;
        }
        let text = self
            .aggregate_draft(tab_id)
            .map(|draft| draft.text.clone())
            .unwrap_or_default();
        // Pipelines are JavaScript-flavoured (shell constructors, unquoted
        // keys), which the JSON grammar would flag as errors.
        let completion = TabCompletion::for_tab(cx, tab_id, CompletionRole::Pipeline);
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("javascript")
                .line_number(true)
                // A pipeline typed on one line wraps at the pane's edge instead of running past it.
                .soft_wrap(true)
                .default_value(text)
                .completion(completion, window, cx)
        });
        let subscription = cx.subscribe_in(
            &editor,
            window,
            move |this: &mut Self,
                  editor: &gpui::Entity<EditorState>,
                  event: &InputEvent,
                  window: &mut Window,
                  cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Change) {
                    let text = editor.read(cx).value().to_string();
                    this.on_aggregate_text_edit(tab_id, text, window, cx);
                }
            },
        );
        let ui = self.aggregate_ui.tab_mut(tab_id);
        ui.text_editor = Some(editor.clone());
        ui.text_subscription = Some(subscription);
        editor
    }

    /// Editors of a stage card, created on first use.
    pub(super) fn aggregate_stage_editors(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<StageEditorHandles> {
        if let Some(editors) = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.stages.get(&stage_id))
        {
            return Some((
                editors.body.clone(),
                editors.operator.clone(),
                editors.custom.clone(),
            ));
        }
        let stage = self
            .aggregate_draft(tab_id)?
            .stages
            .iter()
            .find(|stage| stage.id == stage_id)?
            .clone();
        let completion = TabCompletion::for_tab(cx, tab_id, CompletionRole::Stage(stage_id));
        let body = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("javascript")
                .line_number(false)
                .soft_wrap(true)
                // No room past the last line: a body that fits must leave the wheel to the stage list.
                .scroll_beyond_last_line(Some(0))
                .default_value(stage.body.clone())
                .completion(completion, window, cx)
        });
        let items = operator_items();
        let choice = operator_choice(&stage.operator);
        let selected = items.iter().position(|item| item.name == choice);
        let operator = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(items),
                selected.map(|row| gpui_component::IndexPath::default().row(row)),
                window,
                cx,
            )
            .searchable(true)
        });
        let custom = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("$operator")
                .default_value(stage.operator.clone())
        });
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &body,
            window,
            move |this: &mut Self,
                  editor: &gpui::Entity<EditorState>,
                  event: &InputEvent,
                  _: &mut Window,
                  cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Change) {
                    let text = editor.read(cx).value().to_string();
                    this.on_aggregate_stage_body_edit(tab_id, stage_id, text, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &operator,
            window,
            move |this: &mut Self,
                  _,
                  event: &SelectEvent<SearchableVec<OperatorItem>>,
                  window: &mut Window,
                  cx: &mut Context<Self>| {
                if let SelectEvent::Confirm(Some(choice)) = event {
                    this.on_aggregate_operator_chosen(tab_id, stage_id, choice, window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &custom,
            window,
            move |this: &mut Self,
                  input: &gpui::Entity<InputState>,
                  event: &InputEvent,
                  _: &mut Window,
                  cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Change) {
                    let name = input.read(cx).value().trim().to_string();
                    this.on_aggregate_custom_operator(tab_id, stage_id, name, cx);
                }
            },
        ));
        let editors = StageEditors {
            body: body.clone(),
            operator: operator.clone(),
            custom: custom.clone(),
            _subscriptions: subscriptions,
        };
        self.aggregate_ui
            .tab_mut(tab_id)
            .stages
            .insert(stage_id, editors);
        Some((body, operator, custom))
    }

    /// Pushes the draft into the existing editors after a change that did not
    /// come from them (mode switch, stage operations, format, load).
    pub(super) fn push_aggregate_draft_to_editors(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft(tab_id).cloned() else {
            return;
        };
        let Some(ui) = self.aggregate_ui.tabs.get_mut(&tab_id) else {
            return;
        };
        if let Some(editor) = ui.text_editor.clone() {
            // Compare before writing: `set_value` resets the cursor.
            if editor.read(cx).value().as_ref() != draft.text {
                editor.update(cx, |state, cx| state.set_value(draft.text.clone(), window, cx));
            }
        }
        let live: HashSet<u64> = draft.stages.iter().map(|stage| stage.id).collect();
        if ui.focus.is_some_and(|id| !live.contains(&id)) {
            ui.focus = None;
        }
        if draft.mode != EditorMode::Stages {
            ui.focus = None;
        }
        ui.stages.retain(|id, _| live.contains(id));
        ui.stage_previews.retain(|id, _| live.contains(id));
        ui.stage_views.retain(|id, _| live.contains(id));
        ui.collapsed.retain(|id| live.contains(id));
        for stage in &draft.stages {
            let Some(editors) = ui.stages.get(&stage.id) else {
                continue;
            };
            if editors.body.read(cx).value().as_ref() != stage.body {
                editors
                    .body
                    .update(cx, |state, cx| state.set_value(stage.body.clone(), window, cx));
            }
            let choice = operator_choice(&stage.operator);
            if editors.operator.read(cx).selected_value() != Some(&choice) {
                editors
                    .operator
                    .update(cx, |state, cx| state.set_selected_value(&choice, window, cx));
            }
            if editors.custom.read(cx).value().as_ref() != stage.operator {
                editors
                    .custom
                    .update(cx, |state, cx| state.set_value(stage.operator.clone(), window, cx));
            }
        }
    }

    // ---- edit handlers ------------------------------------------------------

    fn on_aggregate_text_edit(
        &mut self,
        tab_id: u64,
        text: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft(tab_id) else {
            return;
        };
        if draft.text == text {
            return; // echo of a programmatic set_value
        }
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        let _ = draft.apply_text(&text);
        self.aggregate_edited(tab_id, cx);
    }

    fn on_aggregate_stage_body_edit(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        if draft.set_stage_body(stage_id, &text) {
            self.aggregate_ui.tab_mut(tab_id).selected_stage = Some(stage_id);
            self.aggregate_edited(tab_id, cx);
        }
    }

    fn on_aggregate_operator_chosen(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        choice: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        let changed = if choice == CUSTOM_OPERATOR {
            // Keep a custom name that is already there; otherwise start one.
            let current = draft
                .stages
                .iter()
                .find(|stage| stage.id == stage_id)
                .map(|stage| stage.operator.clone());
            match current {
                Some(operator) if operator_choice(&operator) == CUSTOM_OPERATOR => false,
                _ => draft.set_stage_operator(stage_id, "$custom", false),
            }
        } else {
            // The template replaces the body only while it is empty or untouched.
            draft.choose_stage_operator(stage_id, choice)
        };
        if changed {
            self.aggregate_ui.tab_mut(tab_id).selected_stage = Some(stage_id);
            self.push_aggregate_draft_to_editors(tab_id, window, cx);
            self.aggregate_edited(tab_id, cx);
        }
    }

    fn on_aggregate_custom_operator(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        if !name.is_empty() && draft.set_stage_operator(stage_id, &name, false) {
            self.aggregate_edited(tab_id, cx);
        }
    }

    /// Common tail of every edit: refreshes diagnostics, retitles, clears the
    /// notice and re-arms the preview timer.
    pub(super) fn aggregate_edited(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        #[cfg(test)]
        let _timed = view::passes::time(&view::passes::EDIT_NS);
        self.ensure_aggregate_derived(tab_id);
        self.apply_aggregate_diagnostics(tab_id, cx);
        self.aggregate_ui.tab_mut(tab_id).notice = None;
        self.schedule_aggregate_preview(tab_id, cx);
        cx.notify();
    }

    /// Marks parse errors in the text editor (line / column of the shared
    /// parser) so they show as inline diagnostics.
    fn apply_aggregate_diagnostics(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        use gpui_component::highlighter::{Diagnostic, DiagnosticSeverity};
        use gpui_component::input::Position;
        let Some(draft) = self.aggregate_draft(tab_id) else {
            return;
        };
        if draft.mode != EditorMode::Text {
            return;
        }
        self.ensure_aggregate_derived(tab_id);
        let error = self
            .aggregate_derived(tab_id)
            .and_then(|derived| derived.check.text_error.clone());
        let Some(editor) = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.text_editor.clone())
        else {
            return;
        };
        editor.update(cx, |state, cx| {
            let text = state.text().clone();
            if let Some(set) = state.diagnostics_mut() {
                set.reset(&text);
                if let Some(error) = &error {
                    if error.line > 0 {
                        let line = (error.line - 1) as u32;
                        let col = (error.col.saturating_sub(1)) as u32;
                        set.push(
                            Diagnostic::new(
                                Position::new(line, col)..Position::new(line, col + 1),
                                error.message.clone(),
                            )
                            .with_severity(DiagnosticSeverity::Error),
                        );
                    }
                }
            }
            cx.notify();
        });
    }

    // ---- stage operations (buttons) -----------------------------------------

    pub(super) fn aggregate_add_stage(
        &mut self,
        tab_id: u64,
        after: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        draft.add_stage_after(after, "$match");
        self.push_aggregate_draft_to_editors(tab_id, window, cx);
        self.aggregate_edited(tab_id, cx);
    }

    /// Adds a stage in front of `before` (the "+" between two cards, the stage menu).
    pub(super) fn aggregate_add_stage_before(
        &mut self,
        tab_id: u64,
        before: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        draft.add_stage_before(before, "$match");
        self.push_aggregate_draft_to_editors(tab_id, window, cx);
        self.aggregate_edited(tab_id, cx);
    }

    pub(super) fn aggregate_duplicate_stage(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        if draft.duplicate_stage(stage_id).is_some() {
            self.push_aggregate_draft_to_editors(tab_id, window, cx);
            self.aggregate_edited(tab_id, cx);
        }
    }

    /// Opens a stage full size, or (`None`) goes back to the list of cards.
    pub(super) fn aggregate_focus_stage(&mut self, tab_id: u64, stage: Option<u64>, cx: &mut Context<Self>) {
        if self.aggregate_ui.tab_mut(tab_id).focus == stage {
            return;
        }
        let handle = (stage.is_some() && self.aggregate_ui.tab_mut(tab_id).focus_handle.is_none()).then(|| cx.focus_handle());
        let ui = self.aggregate_ui.tab_mut(tab_id);
        ui.focus = stage;
        if handle.is_some() {
            ui.focus_handle = handle;
        }
        // Escape reaches the focus view only through something focused in it: the view takes the focus.
        ui.focus_pending = stage.is_some();
        // What is shown changed: the previews it needs start now, the others' answers are dropped.
        ui.input = None;
        self.schedule_aggregate_preview(tab_id, cx);
        cx.notify();
    }

    /// Previous (`-1`) / next (`1`) stage in focus mode.
    pub(super) fn aggregate_focus_step(&mut self, tab_id: u64, step: isize, cx: &mut Context<Self>) {
        let Some(current) = self.aggregate_ui.tab(tab_id).and_then(|ui| ui.focus) else {
            return;
        };
        let Some(draft) = self.aggregate_draft(tab_id) else {
            return;
        };
        let target = draft
            .stage_index(current)
            .and_then(|at| at.checked_add_signed(step))
            .and_then(|at| draft.stages.get(at))
            .map(|stage| stage.id);
        if let Some(target) = target {
            self.aggregate_focus_stage(tab_id, Some(target), cx);
        }
    }

    pub(super) fn aggregate_delete_stage(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        if draft.delete_stage(stage_id) {
            self.push_aggregate_draft_to_editors(tab_id, window, cx);
            self.aggregate_edited(tab_id, cx);
        }
    }

    pub(super) fn aggregate_toggle_stage(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        let enabled = draft
            .stages
            .iter()
            .find(|stage| stage.id == stage_id)
            .is_some_and(|stage| stage.enabled);
        if draft.set_stage_enabled(stage_id, !enabled) {
            self.push_aggregate_draft_to_editors(tab_id, window, cx);
            self.aggregate_edited(tab_id, cx);
        }
    }

    pub(super) fn aggregate_move_stage(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        target: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        if draft.move_stage(stage_id, target) {
            self.push_aggregate_draft_to_editors(tab_id, window, cx);
            self.aggregate_edited(tab_id, cx);
        }
    }

    /// Collapses / expands the preview under a stage card.
    pub(super) fn aggregate_toggle_stage_preview(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        cx: &mut Context<Self>,
    ) {
        let ui = self.aggregate_ui.tab_mut(tab_id);
        if ui.collapsed.remove(&stage_id) {
            // Expanding needs data.
            self.schedule_aggregate_preview(tab_id, cx);
        } else {
            // Collapsing frees the documents.
            ui.collapsed.insert(stage_id);
            ui.stage_previews.remove(&stage_id);
        }
        cx.notify();
    }

    pub(super) fn set_aggregate_mode(
        &mut self,
        tab_id: u64,
        mode: EditorMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        match draft.set_mode(mode) {
            Ok(()) => {
                self.aggregate_ui.tab_mut(tab_id).notice = None;
                self.push_aggregate_draft_to_editors(tab_id, window, cx);
                self.apply_aggregate_diagnostics(tab_id, cx);
                self.schedule_aggregate_preview(tab_id, cx);
            }
            Err(message) => self.aggregate_ui.tab_mut(tab_id).notice = Some(message),
        }
        cx.notify();
    }

    pub(super) fn set_aggregate_preview_enabled(
        &mut self,
        tab_id: u64,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        draft.preview = enabled;
        if enabled {
            self.schedule_aggregate_preview(tab_id, cx);
        } else {
            // Turning previews off stops what is running and frees results.
            self.stop_aggregate_previews(tab_id, cx);
            let ui = self.aggregate_ui.tab_mut(tab_id);
            ui.main = None;
            ui.stage_previews.clear();
        }
        cx.notify();
    }

    /// Replaces the text with its formatted form (key order preserved).
    pub(super) fn format_aggregate_text(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.aggregate_draft(tab_id) else {
            return;
        };
        match draft.formatted_text() {
            Ok(text) => {
                if let Some(draft) = self.aggregate_draft_mut(tab_id) {
                    let _ = draft.apply_text(&text);
                }
                self.push_aggregate_draft_to_editors(tab_id, window, cx);
                self.aggregate_edited(tab_id, cx);
            }
            Err(error) => {
                self.aggregate_ui.tab_mut(tab_id).notice = Some(format!("Cannot format: {error}"));
                cx.notify();
            }
        }
    }

    // ---- previews -------------------------------------------------------------

    /// Called when the tab first renders: starts the first preview.
    pub(super) fn start_aggregate_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let ui = self.aggregate_ui.tab_mut(tab_id);
        if ui.started {
            return;
        }
        ui.started = true;
        self.schedule_aggregate_preview(tab_id, cx);
    }

    /// Text mode with the preview on and the results beside the editor: one pane shows either of the two.
    pub(in crate::app) fn aggregate_shares_output(&self, tab_id: u64) -> bool {
        self.aggregate_draft(tab_id).is_some_and(|draft| draft.mode == EditorMode::Text && draft.preview)
            && self.results_place(tab_id).is_beside()
    }

    /// Whether the Text editor's preview is on screen: beside the editor while the results are elsewhere, else as
    /// the shared pane's Preview side.
    fn aggregate_preview_on_screen(&self, tab_id: u64) -> bool {
        !self.results_place(tab_id).is_beside()
            || (!self.results_hidden(tab_id)
                && self.aggregate_ui.tab(tab_id).is_none_or(|ui| ui.output == OutputPane::Preview))
    }

    /// Stops the preview requests when the Text preview leaves the screen; when it comes back, asks again unless
    /// it already shows the current pipeline. Runs as the pipeline's tab draws, so it covers every way the
    /// preview is hidden or shown (the pane's switch, Run, Toggle Results, the results' place).
    pub(super) fn sync_aggregate_preview(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some((revision, true)) = self
            .aggregate_draft(tab_id)
            .map(|draft| (draft.revision, draft.mode == EditorMode::Text && draft.preview))
        else {
            return;
        };
        let unseen = !self.aggregate_preview_on_screen(tab_id);
        let ui = self.aggregate_ui.tab_mut(tab_id);
        if std::mem::replace(&mut ui.preview_unseen, unseen) == unseen {
            return;
        }
        if unseen {
            self.stop_aggregate_previews(tab_id, cx);
            return;
        }
        if let Some(slot) = ui.main.as_mut() {
            if slot.status == PreviewStatus::Ready && slot.answers == Some(revision) {
                return;
            }
            slot.status = PreviewStatus::Loading;
        }
        self.schedule_aggregate_preview(tab_id, cx);
    }

    /// Records a preview's failure. The error log folds an event into the previous one with the same text: the
    /// entry is the previews' to clear unless what still waits to be seen in it came from somewhere else. Tabs
    /// whose previews share an entry (one connection lost) each may clear it.
    fn note_preview_failure(&mut self, tab_id: u64, message: &str) {
        let waiting = self.error_log.log.latest_attention().map(|entry| (entry.id, entry.repeat));
        let id = self.report_query_failure(tab_id, message);
        let repeat = self.error_log.log.find(id).map_or(0, |entry| entry.repeat);
        // What this event folded into, when that was still waiting.
        let shared = waiting.filter(|before| before.0 == id);
        let previews = shared.is_none_or(|before| self.aggregate_ui.tabs.values().any(|ui| ui.preview_failure == Some(before)));
        if let Some(before) = shared.filter(|_| previews) {
            for ui in self.aggregate_ui.tabs.values_mut().filter(|ui| ui.preview_failure == Some(before)) {
                ui.preview_failure = Some((id, repeat));
            }
        }
        self.aggregate_ui.tab_mut(tab_id).preview_failure = previews.then_some((id, repeat));
    }

    /// Marks a failed preview's alert seen, unless another failure with the same text has joined it since.
    fn clear_preview_alert(&mut self, alert: Option<(u64, u32)>) {
        let Some((id, repeat)) = alert else {
            return;
        };
        if self.error_log.log.find(id).is_some_and(|entry| entry.repeat == repeat) {
            self.error_log.log.mark_entry_seen(id);
        }
    }

    /// A Run that worked also ends the alert of a preview that will not ask again: one hidden behind the results,
    /// or switched off. A preview on screen says for itself whether it still fails.
    pub(in crate::app) fn aggregate_run_succeeded(&mut self, tab_id: u64) {
        let Some(draft) = self.aggregate_draft(tab_id) else {
            return;
        };
        // Stages mode shows every preview that is on.
        if draft.preview && (draft.mode != EditorMode::Text || self.aggregate_preview_on_screen(tab_id)) {
            return;
        }
        let alert = self.aggregate_ui.tab_mut(tab_id).preview_failure.take();
        self.clear_preview_alert(alert);
    }

    /// The preview `key` answering with `documents`, for tests without a server.
    #[cfg(test)]
    pub(in crate::app) fn answer_preview(&mut self, tab_id: u64, key: SlotKey, documents: &[bson::Document]) {
        let ui = self.aggregate_ui.tab_mut(tab_id);
        let answers = ui.derived.as_ref().map(|derived| derived.revision);
        let slot = ui.slot_mut(key);
        slot.set_docs(PreviewDocs::from_documents(documents), None);
        slot.answers = answers;
    }

    /// Cancels the preview requests in flight and drops the ones not sent yet.
    fn stop_aggregate_previews(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.cancel_aggregate_preview_jobs(tab_id, cx);
        let ui = self.aggregate_ui.tab_mut(tab_id);
        ui.debounce = None;
        ui.queue.clear();
        ui.generation += 1;
    }

    /// The connection state that stands in for the previews of `tab_id`: there is no session to ask and
    /// none on its way, so whatever the slots hold is not an answer to the pipeline on screen.
    pub(in crate::app) fn aggregate_preview_offline(&self, tab_id: u64) -> Option<(String, ResultConnectionState)> {
        let tab = self.workspace.tab(tab_id)?;
        // A fixture answers without a session, until its connection is disconnected.
        if self.scenario_ui.service.is_some() && !self.sessions.was_dropped(&tab.connection_id) {
            return None;
        }
        if self.driver_runtime.sessions.contains_key(&tab.connection_id) {
            return None;
        }
        let state = self.result_connection_state(tab)?;
        (state != ResultConnectionState::Connecting).then(|| (tab.connection_id.clone(), state))
    }

    /// Whether the sample of `key` answers the pipeline on screen: it stays when the connection goes.
    pub(in crate::app) fn aggregate_sample_current(&self, tab_id: u64, key: SlotKey) -> bool {
        self.aggregate_draft(tab_id)
            .zip(self.aggregate_ui.tab(tab_id).and_then(|ui| ui.slot(key)))
            .is_some_and(|(draft, slot)| slot.status == PreviewStatus::Ready && slot.answers == Some(draft.revision))
    }

    /// `connection`'s session is going: the previews sent or queued on it are dropped. Their slots stay
    /// Loading, so they are asked for when a session opens again.
    pub(in crate::app) fn aggregate_connection_released(&mut self, connection: &str, cx: &mut Context<Self>) {
        let tabs: Vec<u64> = self.workspace.tabs().iter().filter(|tab| tab.connection_id == connection).map(|tab| tab.id).collect();
        for tab_id in tabs {
            self.cancel_aggregate_preview_jobs(tab_id, cx);
            if let Some(ui) = self.aggregate_ui.tabs.get_mut(&tab_id) {
                ui.queue.clear();
            }
        }
    }

    /// `connection` is open: the previews that waited for it are asked for.
    pub(in crate::app) fn aggregate_connection_reopened(&mut self, connection: &str, cx: &mut Context<Self>) {
        let waiting: Vec<u64> = self
            .workspace
            .tabs()
            .iter()
            .filter(|tab| tab.connection_id == connection && self.aggregate_ui.tabs.get(&tab.id).is_some_and(TabUi::unanswered))
            .map(|tab| tab.id)
            .collect();
        for tab_id in waiting {
            self.schedule_aggregate_preview(tab_id, cx);
        }
    }

    /// Re-arms the debounce timer and cancels what is in flight.
    pub(super) fn schedule_aggregate_preview(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.cancel_aggregate_preview_jobs(tab_id, cx);
        let ui = self.aggregate_ui.tab_mut(tab_id);
        ui.generation += 1;
        ui.queue.clear();
        let generation = ui.generation;
        ui.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(PREVIEW_DEBOUNCE_MS))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.fire_aggregate_previews(tab_id, generation, cx)
            });
        }));
    }

    fn cancel_aggregate_preview_jobs(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(ui) = self.aggregate_ui.tabs.get_mut(&tab_id) else {
            return;
        };
        // Cancelled jobs stay in `running` until they actually finish, so the
        // concurrency cap counts requests the server may still be running.
        let mut operations = Vec::new();
        let mut fixture_cancels = 0u32;
        for job in ui.running.values_mut().filter(|job| !job.cancelled) {
            job.cancelled = true;
            match job.operation.take() {
                Some(operation) => operations.push(operation),
                None => fixture_cancels += 1,
            }
        }
        for operation in operations {
            drivers::cancel_driver_operation(operation, cx);
        }
        if fixture_cancels > 0 {
            if let Some(service) = self.scenario_ui.service.as_mut() {
                for _ in 0..fixture_cancels {
                    service.fixture_mut().note_aggregate_cancel();
                }
            }
        }
    }

    fn fire_aggregate_previews(&mut self, tab_id: u64, generation: u64, cx: &mut Context<Self>) {
        self.ensure_aggregate_derived(tab_id);
        let Some(draft) = self.aggregate_draft(tab_id).cloned() else {
            return;
        };
        let on_screen = self.aggregate_preview_on_screen(tab_id);
        let no_session = self.workspace.tab(tab_id).is_some_and(|tab| {
            !self.driver_runtime.sessions.contains_key(&tab.connection_id)
                && (self.scenario_ui.service.is_none() || self.sessions.was_dropped(&tab.connection_id))
        });
        let Some(ui) = self.aggregate_ui.tabs.get_mut(&tab_id) else {
            return;
        };
        if ui.generation != generation {
            return;
        }
        ui.debounce = None;
        if !draft.preview {
            return;
        }
        if draft.mode == EditorMode::Text && !on_screen {
            // Nobody sees it: asked for when it shows (`sync_aggregate_preview`).
            ui.stage_previews.clear();
            return;
        }
        let options_ok = draft.options.validate().is_ok();
        let current = ui.derived.as_ref().filter(|derived| derived.revision == draft.revision);
        let valid = options_ok && current.is_some_and(|derived| derived.check.is_valid());
        // Stages mode: each stage previews the stages up to it, so a broken stage only hides itself and what
        // comes after it. `bad` is the (enabled) position of the first stage with an error.
        let bad = current.and_then(|derived| {
            draft
                .enabled_stages()
                .position(|stage| derived.check.stage_error(stage.id).is_some())
        });
        // Stages from this position on cannot be asked for (nothing at all when the options or the analysis are not usable).
        let runnable_below = if options_ok && current.is_some() { bad.unwrap_or(usize::MAX) } else { 0 };
        let mut jobs = Vec::new();
        match draft.mode {
            EditorMode::Text => {
                ui.stage_previews.clear();
                if valid {
                    jobs.push(PreviewJob {
                        key: SlotKey::Main,
                        payload: draft.preview_payload(None),
                        raw: draft.enabled_stages().next().is_none(),
                    });
                }
            }
            EditorMode::Stages => {
                ui.main = None;
                // Focus mode shows one stage with its input: only those two are asked for.
                let focus = ui.focus.and_then(|id| draft.stage_index(id).map(|_| id));
                let mut input = None;
                if let Some(id) = focus {
                    let before = draft.enabled_index(id).or_else(|| {
                        draft.stage_index(id).map(|at| draft.stages[..at].iter().filter(|stage| stage.enabled).count())
                    });
                    match before.and_then(|count| count.checked_sub(1)) {
                        Some(previous) => input = draft.enabled_stages().nth(previous).map(|stage| stage.id),
                        None if options_ok => jobs.push(PreviewJob {
                            key: SlotKey::Input,
                            payload: draft.input_payload(),
                            raw: true,
                        }),
                        None => {}
                    }
                }
                for stage in draft.enabled_stages() {
                    let wanted = match focus {
                        Some(id) => stage.id == id || input == Some(stage.id),
                        None => !ui.collapsed.contains(&stage.id),
                    };
                    let Some(index) = draft.enabled_index(stage.id).filter(|_| wanted) else {
                        continue;
                    };
                    if index >= runnable_below {
                        // Nothing runs for it; the card says why. Old documents stay.
                        ui.slot_mut(SlotKey::Stage(stage.id)).status = PreviewStatus::Invalid;
                        continue;
                    }
                    jobs.push(PreviewJob {
                        key: SlotKey::Stage(stage.id),
                        payload: draft.prefix_payload(index),
                        raw: false,
                    });
                }
            }
        }
        if draft.mode == EditorMode::Text && !valid {
            // Nothing runs; the editor shows the error. Old documents stay.
            ui.slot_mut(SlotKey::Main).status = PreviewStatus::Invalid;
            cx.notify();
            return;
        }
        for job in &jobs {
            ui.slot_mut(job.key).status = PreviewStatus::Loading;
        }
        // No session: nothing is sent, and it is asked for when one opens (`aggregate_connection_reopened`).
        // While the connection opens the slots show as loading; with no attempt under way the panes show the
        // connection instead (`aggregate_preview_offline`).
        if no_session {
            cx.notify();
            return;
        }
        ui.queue = jobs.into();
        self.pump_aggregate_previews(tab_id, cx);
        cx.notify();
    }

    fn pump_aggregate_previews(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        loop {
            let Some(ui) = self.aggregate_ui.tabs.get_mut(&tab_id) else {
                return;
            };
            if ui.running.len() >= MAX_PARALLEL_PREVIEWS {
                return;
            }
            let Some(job) = ui.queue.pop_front() else {
                return;
            };
            let job_id = ui.next_job;
            ui.next_job += 1;
            let generation = ui.generation;
            ui.running.insert(
                job_id,
                RunningJob {
                    key: job.key,
                    raw: job.raw,
                    input_limit: job.payload["preview_input_limit"].as_u64().unwrap_or(0),
                    generation,
                    started: Instant::now(),
                    operation: None,
                    cancelled: false,
                },
            );
            self.start_aggregate_job(tab_id, job_id, job.payload, cx);
        }
    }

    /// Sends one preview request (driver, or the scenario fixture).
    fn start_aggregate_job(
        &mut self,
        tab_id: u64,
        job_id: u64,
        payload: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        let Some((connection, database, collection)) =
            self.workspace.tab(tab_id).map(|tab| {
                (
                    tab.connection_id.clone(),
                    tab.database.clone(),
                    tab.collection.clone(),
                )
            })
        else {
            return;
        };
        let call = AggregateCall {
            connection,
            database,
            collection,
            explain: false,
            payload,
        };
        match self.dispatch_aggregate_call(call, cx) {
            DispatchedAggregate::Done(result) => {
                self.finish_aggregate_job(tab_id, job_id, result, cx);
            }
            DispatchedAggregate::Pending { operation, task } => {
                if let Some(job) = self
                    .aggregate_ui
                    .tabs
                    .get_mut(&tab_id)
                    .and_then(|ui| ui.running.get_mut(&job_id))
                {
                    job.operation = operation;
                }
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    let _ = this.update(cx, |this, cx| {
                        this.finish_aggregate_job(tab_id, job_id, result, cx);
                    });
                })
                .detach();
            }
            DispatchedAggregate::Failed(message) => {
                self.finish_aggregate_job(tab_id, job_id, Err(message), cx);
            }
        }
    }

    fn finish_aggregate_job(
        &mut self,
        tab_id: u64,
        job_id: u64,
        result: Result<AggregateDocs, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(ui) = self.aggregate_ui.tabs.get_mut(&tab_id) else {
            return;
        };
        let Some(job) = ui.running.remove(&job_id) else {
            return;
        };
        let mut failure = None;
        let mut recovered = None;
        // A cancelled or superseded job's answer is dropped; it only frees
        // its slot.
        if !job.cancelled && job.generation == ui.generation {
            let elapsed = u64::try_from(job.started.elapsed().as_millis()).ok();
            // The same generation: no edit since the request was made.
            let answers = ui.derived.as_ref().map(|derived| derived.revision);
            let slot = ui.slot_mut(job.key);
            match result {
                Ok(output) => {
                    slot.set_docs(PreviewDocs::from_documents(&output.documents), elapsed);
                    slot.answers = answers;
                    slot.limited = output.truncated.then_some(job.input_limit);
                    if job.raw {
                        ui.collection_fields = Some(Arc::clone(&ui.slot_mut(job.key).fields));
                    }
                    recovered = Some(ui.preview_failure.take());
                }
                Err(message) if message.contains("operation cancelled") => {
                    slot.status = PreviewStatus::Idle;
                }
                Err(message) => {
                    failure = Some(message.clone());
                    slot.status = PreviewStatus::Failed(message);
                }
            }
        }
        if let Some(message) = failure {
            // Only a preview's own failure is remembered: a Run or Explain failure is
            // never cleared by a later preview.
            self.note_preview_failure(tab_id, &message);
        }
        // The pipeline previews fine now (the session opened, the edit fixed it): the alert it left in the
        // status bar is stale.
        self.clear_preview_alert(recovered.flatten());
        self.pump_aggregate_previews(tab_id, cx);
        cx.notify();
    }
}

/// One aggregate request to the driver (or the fixture).
pub(super) struct AggregateCall {
    pub(super) connection: String,
    pub(super) database: String,
    pub(super) collection: String,
    pub(super) explain: bool,
    pub(super) payload: serde_json::Value,
}

/// Decoded documents of a preview / explain page.
pub(super) struct AggregateDocs {
    pub(super) documents: Vec<bson::Document>,
    /// The page's `truncated` flag: a preview's input limit may have left documents out.
    pub(super) truncated: bool,
}

pub(super) enum DispatchedAggregate {
    /// Answered synchronously (scenario fixture).
    Done(Result<AggregateDocs, String>),
    /// In flight. `operation` is the driver operation to cancel (`None` for
    /// the scenario fixture, which counts cancellations instead).
    Pending {
        operation: Option<DriverQueryOperation>,
        task: Task<Result<AggregateDocs, String>>,
    },
    Failed(String),
}

/// Reads every document of a page lease.
fn decode_page_documents(
    lease: &engine_driver_host::PageLease,
    row_count: u64,
) -> Result<Vec<bson::Document>, String> {
    let mut documents = Vec::with_capacity(row_count as usize);
    for row in 0..row_count {
        let slice = lease
            .indexed_slice(row)
            .map_err(|error| error.to_string())?;
        let raw = bson::raw::RawDocument::from_bytes(slice.as_bytes())
            .map_err(|error| error.to_string())?;
        documents.push(bson::Document::try_from(raw).map_err(|error| error.to_string())?);
    }
    Ok(documents)
}

impl AppRoot {
    /// Runs one `mongo_aggregate` / `mongo_aggregate_explain` request whose
    /// output is read once and released (previews, Explain).
    pub(super) fn dispatch_aggregate_call(
        &mut self,
        call: AggregateCall,
        cx: &mut Context<Self>,
    ) -> DispatchedAggregate {
        if let Some(service) = self.scenario_ui.service.as_mut() {
            let latency = service.fixture().aggregate_latency();
            let result = service
                .query_mongo_aggregate(
                    &call.connection,
                    &call.database,
                    &call.collection,
                    call.explain,
                    &call.payload,
                    0,
                    50,
                )
                .and_then(|page| {
                    decode_page_documents(&page.lease, page.page.row_count)
                        .map(|documents| AggregateDocs { documents, truncated: page.page.flags.truncated })
                });
            if latency.is_zero() {
                return DispatchedAggregate::Done(result);
            }
            // A slow server: the answer arrives later (tests drive the clock).
            let task = cx.background_executor().spawn({
                let executor = cx.background_executor().clone();
                async move {
                    executor.timer(latency).await;
                    result
                }
            });
            return DispatchedAggregate::Pending {
                operation: None,
                task,
            };
        }
        let prepared = match self.begin_driver_query(&call.connection) {
            Ok(prepared) => prepared,
            Err(error) => return DispatchedAggregate::Failed(error.to_string()),
        };
        #[cfg(test)]
        if let Some(late) = self.aggregate_ui.answer_late {
            let executor = cx.background_executor().clone();
            let task = cx.background_executor().spawn(async move {
                executor.timer(late).await;
                Err("operation cancelled".into())
            });
            return DispatchedAggregate::Pending { operation: None, task };
        }
        let drivers::PreparedDriverQuery {
            session,
            runner,
            operation,
        } = prepared;
        let request = QueryRequest {
            kind: if call.explain {
                "mongo_aggregate_explain".into()
            } else {
                "mongo_aggregate".into()
            },
            operation_id: operation.operation_id,
            database: Some(call.database),
            object: Some(call.collection),
            offset: 0,
            limit: 200,
            payload: call.payload,
        };
        let request_json = serde_json::to_string(&request).expect("aggregate request serializes");
        let task = cx.background_executor().spawn(async move {
            // No session lock while the server works (see run_active_mongo_request).
            // `smol::unblock`: see run_active_mongo_request.
            smol::unblock(move || {
                let page = runner
                    .open_query(&request_json)
                    .map_err(|error| error.to_string())?;
                // Every path after `open_query` frees the page: a poisoned
                // session lock must not leak it in the driver's page cache.
                let mut session = session.lock().map_err(|_| {
                    runner.release_page(page.page_id);
                    "Driver session lock poisoned".to_string()
                })?;
                session
                    .adopt_page(&runner, page.page_id)
                    .map_err(|error| error.to_string())?;
                let decoded = session
                    .acquire_page(page.page_id, 0, page.row_count)
                    .map_err(|error| error.to_string())
                    .and_then(|lease| decode_page_documents(&lease, page.row_count));
                // Previews never keep a driver page: they are decoded and freed.
                let _ = session.release_page(page.page_id);
                decoded.map(|documents| AggregateDocs { documents, truncated: page.flags.truncated })
            })
            .await
        });
        DispatchedAggregate::Pending {
            operation: Some(operation),
            task,
        }
    }
}
