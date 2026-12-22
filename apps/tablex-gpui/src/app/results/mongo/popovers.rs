use super::super::super::*;
use super::super::column_pick::{new_column_pick, set_column_pick, ColumnChoice, ColumnPick, ColumnPickEvent};
use super::builder::scoped_path;
use crate::mongo_result::{MongoFilterMenu, MongoFilterMode, MongoFilterRule, MAX_GROUP_DEPTH};
use gpui_component::checkbox::Checkbox;
use gpui_component::combobox::Combobox;

/// What a choice of [`AppRoot::mongo_choice_button`] does.
type ChoiceAction = Box<dyn Fn(&mut AppRoot, &mut Context<AppRoot>) + 'static>;

/// The field picker of one row of the builder (a rule, a sort key or a projection field), and what its list was made from: the
/// list is made again only when that changes (not on every frame).
pub(in crate::app) struct FieldPick {
    pub(in crate::app) pick: ColumnPick,
    source: PickSource,
}

/// What a field list is made of: the sample's fields (which sample, inside which array), or the columns the results have shown, and
/// the row's own field when it is none of them (a typed path).
#[derive(PartialEq)]
struct PickSource {
    catalog: usize,
    scope: String,
    columns: usize,
    typed: Option<String>,
}

impl AppRoot {
    /// The field picker of row `id`: the fields of the sample (or of the results) inside `scope` and the row's own (a typed path
    /// is no sampled field). Built on first use; its list is renewed only when its source changed.
    fn mongo_filter_field_pick(
        &mut self,
        tab_id: u64,
        id: u64,
        field: &str,
        scope: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ColumnPick {
        let source = self.mongo_pick_source(tab_id, scope, field);
        let renew = self.mongo_ui.filter_field_picks.get(&(tab_id, id)).map(|entry| entry.source != source);
        if let Some(renew) = renew {
            let items = renew.then(|| self.mongo_pick_items(tab_id, scope, field));
            let Some(entry) = self.mongo_ui.filter_field_picks.get_mut(&(tab_id, id)) else {
                unreachable!("the entry was there a moment ago");
            };
            if let Some(items) = items {
                set_column_pick(&entry.pick, items, field, window, cx);
                entry.source = source;
            } else if entry.pick.read(cx).selected_value().as_deref().unwrap_or_default() != field {
                let field = field.to_owned();
                entry.pick.update(cx, |state, cx| state.set_selected_values(&[field], window, cx));
            }
            return entry.pick.clone();
        }
        let pick = new_column_pick(self.mongo_pick_items(tab_id, scope, field), field, window, cx);
        cx.subscribe_in(&pick, window, move |this: &mut Self, _, event: &ColumnPickEvent, window, cx| {
            if let ColumnPickEvent::Change(picked) = event {
                if let Some(name) = picked.first().cloned() {
                    this.select_mongo_filter_field(tab_id, id, name, window, cx);
                }
            }
        })
        .detach();
        self.mongo_ui.filter_field_picks.insert((tab_id, id), FieldPick { pick: pick.clone(), source });
        pick
    }

    fn mongo_pick_source(&self, tab_id: u64, scope: &str, field: &str) -> PickSource {
        let catalog = self.mongo_field_catalog(tab_id);
        // (How many columns the results have shown, and whether the field is one), without making a list of them.
        let (columns, listed) = match &catalog {
            Some(catalog) => (0, !catalog.types_of(&scoped_path(scope, field)).is_empty()),
            None => match self.workspace.runtime(tab_id).filter(|runtime| !runtime.mongo.known_columns.is_empty()) {
                Some(runtime) => (runtime.mongo.known_columns.len(), runtime.mongo.known_columns.iter().any(|name| name == field)),
                None => {
                    let grid = self.grid(tab_id);
                    let count = grid.column_count();
                    (count, (0..count).any(|column| grid.column_name(column) == Some(field)))
                }
            },
        };
        PickSource {
            catalog: catalog.as_ref().map_or(0, |catalog| std::sync::Arc::as_ptr(catalog) as usize),
            scope: scope.to_owned(),
            columns,
            typed: (!field.is_empty() && !listed).then(|| field.to_owned()),
        }
    }

    /// The list of a field picker: the fields with their types and how many documents have them, and the row's own field.
    fn mongo_pick_items(&self, tab_id: u64, scope: &str, field: &str) -> Vec<ColumnChoice> {
        let mut choices = self.mongo_field_choices(tab_id, scope);
        if !field.is_empty() && !choices.iter().any(|(name, _)| name == field) {
            choices.push((field.to_owned(), None));
        }
        let two_lines = choices.iter().any(|(_, comment)| comment.is_some());
        choices.iter().map(|(name, comment)| ColumnChoice::new(name, comment.as_deref(), two_lines)).collect()
    }

    /// The searchable field list of row `id`, as tall as the controls beside it.
    fn mongo_field_control(&self, id: u64, pick: &ColumnPick, placeholder: gpui::SharedString, width: gpui::Pixels) -> AnyElement {
        div()
            .debug_selector(move || format!("mongo-filter-field-control-{id}"))
            .w(width)
            .flex_shrink_0()
            .h(px(32.0))
            // Searchable, and offers what was typed: a nested path (`a.b`) or a field the sample lacks.
            .child(<Combobox<_> as Styled>::h(
                Combobox::new(pick)
                    .with_size(gpui_component::Size::XSmall)
                    .placeholder(placeholder)
                    .search_placeholder(t!("grid.search_columns"))
                    .menu_width(px(260.0)),
                px(32.0),
            ))
            .into_any_element()
    }
}

impl AppRoot {
    #[allow(clippy::too_many_arguments)] // each parameter is one input of the operation; a parameter struct would only rename the list
    pub(in crate::app) fn render_mongo_column_popover(
        &mut self,
        tab_id: u64,
        columns: Vec<String>,
        visible_columns: HashSet<String>,
        projection_draft_columns: HashSet<String>,
        column_tab: crate::mongo_result::MongoColumnTab,
        column_search: String,
        pending: usize,
        open: bool,
        trigger: Button,
        search_editor: gpui::Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = match column_tab {
            crate::mongo_result::MongoColumnTab::Visible => visible_columns,
            crate::mongo_result::MongoColumnTab::Projection => projection_draft_columns.clone(),
        };
        // Visible tab: columns outside the projection draft are not available.
        let unavailable = match column_tab {
            crate::mongo_result::MongoColumnTab::Visible => columns
                .iter()
                .filter(|name| !projection_draft_columns.contains(*name))
                .cloned()
                .collect(),
            crate::mongo_result::MongoColumnTab::Projection => HashSet::new(),
        };
        let tab_visible = Button::new(("mongo-column-tab-visible", tab_id))
            .with_size(gpui_component::Size::XSmall)
            .debug_selector(|| "mongo-column-tab-visible".into())
            .label("Visible")
            .flex_1()
            .h(px(24.0))
            .compact()
            .ghost()
            .selected(column_tab == crate::mongo_result::MongoColumnTab::Visible)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_mongo_column_tab(tab_id, crate::mongo_result::MongoColumnTab::Visible, cx);
            }));
        let tab_projection = Button::new(("mongo-column-tab-projection", tab_id))
            .with_size(gpui_component::Size::XSmall)
            .debug_selector(|| "mongo-column-tab-projection".into())
            .label("Projection")
            .flex_1()
            .h(px(24.0))
            .compact()
            .ghost()
            .selected(column_tab == crate::mongo_result::MongoColumnTab::Projection)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_mongo_column_tab(
                    tab_id,
                    crate::mongo_result::MongoColumnTab::Projection,
                    cx,
                );
            }));
        let tab_switch = div()
            .debug_selector(|| "mongo-column-tabs".into())
            .h(px(26.0))
            .w_full()
            .flex()
            .items_center()
            .gap(px(0.0))
            .p(px(2.0))
            .rounded(px(6.0))
            .bg(theme::background())
            .child(tab_visible)
            .child(tab_projection)
            .into_any_element();
        let footer = match column_tab {
            crate::mongo_result::MongoColumnTab::Visible => column_picker_footer(
                "mongo-column",
                "At least one column stays visible",
                Button::new(("mongo-column-show-all", tab_id))
                    .with_size(gpui_component::Size::XSmall)
                    .label("Show all")
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.show_all_mongo_columns(tab_id, cx);
                    })),
            ),
            crate::mongo_result::MongoColumnTab::Projection => column_picker_footer(
                "mongo-column",
                "Projection applies on query",
                div()
                    .flex()
                    .gap(px(4.0))
                    .child(
                        Button::new(("mongo-column-select-all", tab_id))
                            .with_size(gpui_component::Size::XSmall)
                            .label("Select all")
                            .compact()
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_all_mongo_projection(tab_id, cx);
                            })),
                    )
                    .child(
                        Button::new(("mongo-column-apply", tab_id))
                            .with_size(gpui_component::Size::XSmall)
                            .label("Apply")
                            .compact()
                            .primary()
                            .disabled(pending > 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.apply_mongo_projection(tab_id, cx);
                            })),
                    ),
            ),
        };
        self.render_column_picker(
            ColumnPicker {
                prefix: "mongo-column",
                tab_id,
                columns,
                selected,
                unavailable,
                search: column_search,
                open,
                locked: false,
                tabs: Some(tab_switch),
                footer,
                trigger,
                search_editor,
            },
            move |this, name, cx| this.toggle_mongo_column(tab_id, name, cx),
            move |this, open, cx| this.set_mongo_columns_open(tab_id, open, cx),
            cx,
        )
    }

    /// The menu a rule's operator, a rule's value type or a group's all-of / any-of button opens. `modes` is what the operator
    /// menu offers (the operators that fit the field's type).
    pub(in crate::app) fn render_mongo_filter_menu(
        &self,
        tab_id: u64,
        target: MongoFilterMenu,
        rule: &MongoFilterRule,
        modes: Vec<MongoFilterMode>,
        trigger: Button,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rule_id = match target {
            MongoFilterMenu::Mode(rule_id) | MongoFilterMenu::ValueType(rule_id) | MongoFilterMenu::Group(rule_id) => rule_id,
        };
        let root = cx.entity().downgrade();
        match target {
            MongoFilterMenu::Mode(_) => {
                let selected = rule.mode;
                trigger
                    .dropdown_menu(move |mut menu, _, _| {
                        for mode in modes.iter().copied() {
                            let root = root.clone();
                            menu = menu.item(
                                PopupMenuItem::new(mongo_filter_mode_label(mode))
                                    .checked(mode == selected)
                                    .on_click(move |_, _, app| {
                                        let _ = root.update(app, |this, cx| {
                                            this.update_mongo_filter_rule(tab_id, rule_id, |rule| rule.mode = mode, cx);
                                        });
                                    }),
                            );
                        }
                        menu.max_w(px(260.0)).max_h(px(340.0)).scrollable(true)
                    })
                    .into_any_element()
            }
            MongoFilterMenu::ValueType(_) => {
                let selected = rule.value_type;
                trigger
                    .dropdown_menu(move |mut menu, _, _| {
                        for value_type in [
                            crate::mongo_result::MongoFilterValueType::Auto,
                            crate::mongo_result::MongoFilterValueType::String,
                            crate::mongo_result::MongoFilterValueType::Number,
                            crate::mongo_result::MongoFilterValueType::Boolean,
                            crate::mongo_result::MongoFilterValueType::ObjectId,
                            crate::mongo_result::MongoFilterValueType::Date,
                            crate::mongo_result::MongoFilterValueType::Int32,
                            crate::mongo_result::MongoFilterValueType::Int64,
                            crate::mongo_result::MongoFilterValueType::Decimal128,
                            crate::mongo_result::MongoFilterValueType::Json,
                        ] {
                            let root = root.clone();
                            menu = menu.item(
                                PopupMenuItem::new(mongo_filter_type_label(value_type))
                                    .checked(value_type == selected)
                                    .on_click(move |_, _, app| {
                                        let _ = root.update(app, |this, cx| {
                                            this.update_mongo_filter_rule(tab_id, rule_id, |rule| rule.value_type = value_type, cx);
                                        });
                                    }),
                            );
                        }
                        menu.max_w(px(160.0)).max_h(px(300.0)).scrollable(true)
                    })
                    .into_any_element()
            }
            MongoFilterMenu::Group(_) => {
                let selected_any = rule.mode == MongoFilterMode::AnyOf;
                trigger
                    .dropdown_menu(move |mut menu, _, _| {
                        for any in [false, true] {
                            let root = root.clone();
                            let mode = if any { MongoFilterMode::AnyOf } else { MongoFilterMode::AllOf };
                            menu = menu.item(
                                PopupMenuItem::new(mongo_filter_mode_label(mode))
                                    .checked(any == selected_any)
                                    .on_click(move |_, _, app| {
                                        let _ = root.update(app, |this, cx| {
                                            this.set_mongo_group_any(tab_id, rule_id, any, cx);
                                        });
                                    }),
                            );
                        }
                        menu.max_w(px(220.0))
                    })
                    .into_any_element()
            }
        }
    }

    /// A button that opens a menu of two or more choices: the label of the one that is on, the rest listed.
    fn mongo_choice_button(
        &self,
        id: gpui::ElementId,
        selected: usize,
        choices: Vec<(&'static str, ChoiceAction)>,
        width: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let root = cx.entity().downgrade();
        let label = choices[selected].0;
        let choices: Vec<_> = choices.into_iter().map(|(text, action)| (text, std::rc::Rc::new(action))).collect();
        Button::new(id)
            .with_size(gpui_component::Size::XSmall)
            .compact()
            .outline()
            .dropdown_caret(true)
            .h(px(32.0))
            .w(width)
            .label(label)
            .dropdown_menu(move |mut menu, _, _| {
                for (at, (text, action)) in choices.iter().enumerate() {
                    let (root, action) = (root.clone(), action.clone());
                    menu = menu.item(PopupMenuItem::new(*text).checked(at == selected).on_click(move |_, _, app| {
                        let _ = root.update(app, |this, cx| action(this, cx));
                    }));
                }
                menu.max_w(px(220.0))
            })
            .into_any_element()
    }

    /// The rules of a group (the root is group 0) and the groups in it, one under the other. `scope` is the array of documents
    /// they are inside (empty: the collection itself); `depth` how many groups deep the list is (the root's is 1).
    #[allow(clippy::too_many_arguments)] // each parameter is one input of the operation; a parameter struct would only rename the list
    fn render_mongo_rule_list(
        &mut self,
        tab_id: u64,
        rules: &[MongoFilterRule],
        scope: &str,
        depth: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        rules
            .iter()
            .map(|rule| {
                if rule.mode.is_group() {
                    self.render_mongo_group(tab_id, rule.id, rule.mode == MongoFilterMode::AnyOf, &rule.children, scope, depth + 1, window, cx)
                } else {
                    self.render_mongo_rule(tab_id, rule, scope, depth, window, cx)
                }
            })
            .collect()
    }

    /// A group: its all-of / any-of switch, the buttons that add to it, and what it holds. The root (id 0) has no remove button.
    /// `depth` is how deep the list of what it holds is.
    #[allow(clippy::too_many_arguments)] // each parameter is one input of the operation; a parameter struct would only rename the list
    fn render_mongo_group(
        &mut self,
        tab_id: u64,
        id: u64,
        any: bool,
        children: &[MongoFilterRule],
        scope: &str,
        depth: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let switch_rule = MongoFilterRule::group(id, any);
        let switch_button = Button::new(mongo_filter_element_id("mongo-filter-group-switch", tab_id, id))
            .with_size(gpui_component::Size::XSmall)
            .label(mongo_filter_mode_label(switch_rule.mode))
            .compact()
            .outline()
            .dropdown_caret(true)
            .h(px(28.0));
        let switch = div()
            .debug_selector(move || format!("mongo-filter-group-switch-{id}"))
            .child(self.render_mongo_filter_menu(tab_id, MongoFilterMenu::Group(id), &switch_rule, Vec::new(), switch_button, cx));
        let add_rule = Button::new(mongo_filter_element_id("mongo-filter-add-rule", tab_id, id))
            .debug_selector(move || format!("mongo-filter-add-rule-{id}"))
            .with_size(gpui_component::Size::XSmall)
            .icon(Icon::new(IconName::Plus).size(px(14.0)))
            .label(t!("grid.add_rule"))
            .compact()
            .ghost()
            .h(px(28.0))
            .on_click(cx.listener(move |this, _, _, cx| this.add_mongo_filter_rule_in(tab_id, id, cx)));
        let add_group = (depth < MAX_GROUP_DEPTH).then(|| {
            Button::new(mongo_filter_element_id("mongo-filter-add-group", tab_id, id))
                .debug_selector(move || format!("mongo-filter-add-group-{id}"))
                .with_size(gpui_component::Size::XSmall)
                .icon(Icon::new(IconName::Plus).size(px(14.0)))
                .label(t!("mongo_view.add_group"))
                .compact()
                .ghost()
                .h(px(28.0))
                .on_click(cx.listener(move |this, _, _, cx| this.add_mongo_filter_group(tab_id, id, cx)))
        });
        let remove = (id != 0).then(|| {
            ui::icon_button(mongo_filter_element_id("mongo-filter-remove-group", tab_id, id), IconName::Close, t!("mongo_view.remove_group"))
                .debug_selector(move || format!("mongo-filter-remove-group-{id}"))
                .with_size(gpui_component::Size::XSmall)
                .on_click(cx.listener(move |this, _, _, cx| this.remove_mongo_filter_rule(tab_id, id, cx)))
        });
        let header = div()
            .h(px(28.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(switch)
            .child(div().flex_1())
            .child(add_rule)
            .children(add_group)
            .children(remove);
        let rows = self.render_mongo_rule_list(tab_id, children, scope, depth, window, cx);
        div()
            .debug_selector(move || format!("mongo-filter-group-{id}"))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .when(id != 0, |group| group.pl(px(10.0)).border_l_2().border_color(theme::border()))
            .child(header)
            .children(rows)
            .into_any_element()
    }

    /// One rule: field, operator, value type, value (and the ignore-case switch of a text operator); an array match also shows the
    /// rules its elements must match.
    #[allow(clippy::too_many_arguments)] // each parameter is one input of the operation; a parameter struct would only rename the list
    fn render_mongo_rule(
        &mut self,
        tab_id: u64,
        rule: &MongoFilterRule,
        scope: &str,
        depth: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rule_id = rule.id;
        let mode = rule.mode;
        let modes = self.mongo_modes_for(tab_id, scope, &rule.field, mode);
        let field_pick = self.mongo_filter_field_pick(tab_id, rule_id, &rule.field, scope, window, cx);
        let value_editor = mode.needs_value().then(|| self.mongo_filter_rule_editor(tab_id, rule_id, rule.value.clone(), false, window, cx));
        let mode_button = mongo_filter_dropdown_button(
            mongo_filter_element_id("mongo-filter-mode", tab_id, rule_id),
            mongo_filter_mode_label(mode),
            px(150.0),
            format!("mongo-filter-mode-label-{rule_id}"),
        );
        let type_button = mongo_filter_dropdown_button(
            mongo_filter_element_id("mongo-filter-type", tab_id, rule_id),
            mongo_filter_type_label(rule.value_type),
            px(88.0),
            format!("mongo-filter-type-label-{rule_id}"),
        )
        .disabled(!mode.uses_value_type());
        let remove = ui::icon_button(
            mongo_filter_element_id("mongo-filter-remove", tab_id, rule_id),
            IconName::Close,
            t!("grid.remove_rule"),
        )
        .debug_selector(move || format!("mongo-filter-remove-{rule_id}"))
        .with_size(gpui_component::Size::XSmall)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.remove_mongo_filter_rule(tab_id, rule_id, cx);
        }));
        let mut row = div()
            .debug_selector(|| "mongo-filter-rule-row".into())
            .h(px(32.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(self.mongo_field_control(rule_id, &field_pick, t!("grid.column").into(), px(130.0)))
            .child(
                div()
                    .debug_selector(|| "mongo-filter-mode-control".into())
                    .flex_shrink_0()
                    .child(div().debug_selector(move || format!("mongo-filter-mode-control-{rule_id}")).child(self.render_mongo_filter_menu(
                        tab_id,
                        MongoFilterMenu::Mode(rule_id),
                        rule,
                        modes,
                        mode_button,
                        cx,
                    ))),
            )
            .child(if mode == MongoFilterMode::ElemMatch {
                // An array match has no value: its rules are below. The space keeps the columns of the rows aligned.
                div().w(px(88.0)).flex_shrink_0().into_any_element()
            } else {
                div()
                    .debug_selector(move || format!("mongo-filter-type-control-{rule_id}"))
                    .flex_shrink_0()
                    .child(self.render_mongo_filter_menu(tab_id, MongoFilterMenu::ValueType(rule_id), rule, Vec::new(), type_button, cx))
                    .into_any_element()
            });
        if let Some(value_editor) = value_editor {
            let editor = value_editor.clone();
            row = row.child(
                div()
                    .debug_selector(move || format!("mongo-filter-value-control-{rule_id}"))
                    .flex_1()
                    .min_w(px(80.0))
                    .h(px(32.0))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        editor.update(cx, |state, cx| state.focus(window, cx));
                        window.prevent_default();
                    })
                    .child(<Input as Styled>::h(
                        Input::new(&value_editor).appearance(true).with_size(gpui_component::Size::XSmall),
                        px(32.0),
                    )),
            );
        } else if mode == MongoFilterMode::ElemMatch {
            row = row.child(div().flex_1().min_w(px(80.0)));
        } else {
            row = row.child(
                div()
                    .flex_1()
                    .min_w(px(80.0))
                    .h(px(32.0))
                    .flex()
                    .items_center()
                    .px(px(8.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(theme::border())
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(t!("grid.no_value")),
            );
        }
        if mode.is_text() {
            row = row.child(
                Button::new(mongo_filter_element_id("mongo-filter-ignore-case", tab_id, rule_id))
                    .debug_selector(move || format!("mongo-filter-ignore-case-{rule_id}"))
                    .with_size(gpui_component::Size::XSmall)
                    .label("Aa")
                    .tooltip(t!("mongo_view.ignore_case"))
                    .compact()
                    .ghost()
                    .selected(rule.ignore_case)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_mongo_filter_rule(tab_id, rule_id, |rule| rule.ignore_case = !rule.ignore_case, cx);
                    })),
            );
        }
        let mut block = div().flex().flex_col().gap(px(4.0)).child(row.child(remove));
        if mode.is_list() {
            block = block.child(
                div().pl(px(2.0)).text_size(px(10.0)).text_color(theme::text_muted()).child(t!("mongo_view.list_hint")),
            );
        }
        if mode == MongoFilterMode::ElemMatch {
            // The rules of the array's elements: their fields are the elements', so the list is the array's.
            let inner = scoped_path(scope, &rule.field);
            let rows = self.render_mongo_rule_list(tab_id, &rule.children, &inner, depth + 1, window, cx);
            let add_rule = Button::new(mongo_filter_element_id("mongo-filter-add-rule", tab_id, rule_id))
                .debug_selector(move || format!("mongo-filter-add-rule-{rule_id}"))
                .with_size(gpui_component::Size::XSmall)
                .icon(Icon::new(IconName::Plus).size(px(14.0)))
                .label(t!("grid.add_rule"))
                .compact()
                .ghost()
                .h(px(28.0))
                .on_click(cx.listener(move |this, _, _, cx| this.add_mongo_filter_rule_in(tab_id, rule_id, cx)));
            let add_group = (depth + 1 < MAX_GROUP_DEPTH).then(|| {
                Button::new(mongo_filter_element_id("mongo-filter-add-group", tab_id, rule_id))
                    .debug_selector(move || format!("mongo-filter-add-group-{rule_id}"))
                    .with_size(gpui_component::Size::XSmall)
                    .icon(Icon::new(IconName::Plus).size(px(14.0)))
                    .label(t!("mongo_view.add_group"))
                    .compact()
                    .ghost()
                    .h(px(28.0))
                    .on_click(cx.listener(move |this, _, _, cx| this.add_mongo_filter_group(tab_id, rule_id, cx)))
            });
            block = block.child(
                div()
                    .debug_selector(move || format!("mongo-filter-elem-match-{rule_id}"))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .pl(px(10.0))
                    .border_l_2()
                    .border_color(theme::border())
                    .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("mongo_view.elem_match_hint")))
                    .children(rows)
                    .child(div().flex().gap(px(4.0)).child(add_rule).children(add_group)),
            );
        }
        block.into_any_element()
    }

    /// The fields of the result: which to show (or hide) and whether `_id` stays.
    fn render_mongo_projection(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(projection) = self.workspace.runtime(tab_id).map(|runtime| runtime.mongo.projection.clone()) else {
            return div().into_any_element();
        };
        let hide = projection.hide;
        let mode = self.mongo_choice_button(
            ("mongo-projection-mode", tab_id).into(),
            usize::from(hide),
            vec![
                (tstatic!("mongo_view.show_only"), Box::new(move |this, cx| this.set_mongo_projection_hide(tab_id, false, cx))),
                (tstatic!("mongo_view.hide_fields"), Box::new(move |this, cx| this.set_mongo_projection_hide(tab_id, true, cx))),
            ],
            px(120.0),
            cx,
        );
        let show_id = Checkbox::new(("mongo-projection-id", tab_id))
            .checked(projection.show_id)
            .label(ts!("mongo_view.show_id"))
            .on_click(cx.listener(move |this, checked: &bool, _, cx| this.set_mongo_projection_id(tab_id, *checked, cx)));
        let mut rows = Vec::with_capacity(projection.fields.len());
        for entry in &projection.fields {
            let id = entry.id;
            let pick = self.mongo_filter_field_pick(tab_id, id, &entry.field, "", window, cx);
            rows.push(
                div()
                    .debug_selector(move || format!("mongo-projection-row-{id}"))
                    .h(px(32.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(self.mongo_field_control(id, &pick, t!("mongo_view.pick_field").into(), px(260.0)))
                    .child(
                        ui::icon_button(("mongo-projection-remove", id), IconName::Close, t!("mongo_view.remove_item"))
                            .debug_selector(move || format!("mongo-projection-remove-{id}"))
                            .with_size(gpui_component::Size::XSmall)
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_mongo_projection_field(tab_id, id, cx))),
                    ),
            );
        }
        div()
            .debug_selector(|| "mongo-builder-projection".into())
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .h(px(32.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(46.0)).text_size(px(12.0)).text_color(theme::text()).child(t!("mongo_view.builder_fields")))
                    .child(mode)
                    .child(div().debug_selector(|| "mongo-projection-id".into()).child(show_id))
                    .child(div().flex_1())
                    .child(
                        Button::new(("mongo-projection-add", tab_id))
                            .debug_selector(|| "mongo-projection-add".into())
                            .with_size(gpui_component::Size::XSmall)
                            .icon(Icon::new(IconName::Plus).size(px(14.0)))
                            .label(t!("mongo_view.add_field"))
                            .compact()
                            .ghost()
                            .h(px(28.0))
                            .on_click(cx.listener(move |this, _, _, cx| this.add_mongo_projection_field(tab_id, cx))),
                    ),
            )
            .children(rows)
            .into_any_element()
    }

    /// The sort keys, in the order they sort by.
    fn render_mongo_sort(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let keys = self.workspace.runtime(tab_id).map(|runtime| runtime.mongo.sort_keys.clone()).unwrap_or_default();
        let mut rows = Vec::with_capacity(keys.len());
        for key in &keys {
            let id = key.id;
            let pick = self.mongo_filter_field_pick(tab_id, id, &key.field, "", window, cx);
            let direction = self.mongo_choice_button(
                ("mongo-sort-direction", id).into(),
                usize::from(key.descending),
                vec![
                    (tstatic!("mongo_view.sort_ascending"), Box::new(move |this, cx| this.set_mongo_sort_descending(tab_id, id, false, cx))),
                    (tstatic!("mongo_view.sort_descending"), Box::new(move |this, cx| this.set_mongo_sort_descending(tab_id, id, true, cx))),
                ],
                px(130.0),
                cx,
            );
            rows.push(
                div()
                    .debug_selector(move || format!("mongo-sort-row-{id}"))
                    .h(px(32.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(self.mongo_field_control(id, &pick, t!("mongo_view.pick_field").into(), px(260.0)))
                    .child(div().debug_selector(move || format!("mongo-sort-direction-{id}")).child(direction))
                    .child(
                        ui::icon_button(("mongo-sort-remove", id), IconName::Close, t!("mongo_view.remove_item"))
                            .debug_selector(move || format!("mongo-sort-remove-{id}"))
                            .with_size(gpui_component::Size::XSmall)
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_mongo_sort_key(tab_id, id, cx))),
                    ),
            );
        }
        div()
            .debug_selector(|| "mongo-builder-sort".into())
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .h(px(32.0))
                    .flex()
                    .items_center()
                    .child(div().text_size(px(12.0)).text_color(theme::text()).child(t!("mongo_view.builder_sort")))
                    .child(div().flex_1())
                    .child(
                        Button::new(("mongo-sort-add", tab_id))
                            .debug_selector(|| "mongo-sort-add".into())
                            .with_size(gpui_component::Size::XSmall)
                            .icon(Icon::new(IconName::Plus).size(px(14.0)))
                            .label(t!("mongo_view.add_sort"))
                            .compact()
                            .ghost()
                            .h(px(28.0))
                            .on_click(cx.listener(move |this, _, _, cx| this.add_mongo_sort_key(tab_id, cx))),
                    ),
            )
            .children(rows)
            .into_any_element()
    }

    /// The Skip and Limit boxes.
    fn render_mongo_window(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div().debug_selector(|| "mongo-builder-window".into()).h(px(32.0)).flex().items_center().gap(px(8.0));
        for (limit, label) in [(false, t!("mongo_view.skip")), (true, t!("mongo_view.limit"))] {
            let editor = self.mongo_window_editor(tab_id, limit, window, cx);
            let focus = editor.clone();
            row = row.child(div().text_size(px(12.0)).text_color(theme::text()).child(label)).child(
                div()
                    .debug_selector(move || format!("mongo-builder-{}", if limit { "limit" } else { "skip" }))
                    .w(px(90.0))
                    .h(px(32.0))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        focus.update(cx, |state, cx| state.focus(window, cx));
                        window.prevent_default();
                    })
                    .child(<Input as Styled>::h(
                        Input::new(&editor).appearance(true).with_size(gpui_component::Size::XSmall),
                        px(32.0),
                    )),
            );
        }
        row.into_any_element()
    }

    /// The read-only preview of the find the builder describes, with Copy and Open in Script.
    fn render_mongo_builder_preview(&mut self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let preview = self.mongo_builder_preview(tab_id);
        let ready = preview.is_ok();
        let body = match preview {
            Ok(text) => super::super::query_preview_body("mongo-builder", tab_id, "javascript", Some(text), String::new(), t!("grid.copy_query").into()),
            Err(message) => div()
                .debug_selector(|| "mongo-builder-preview-error".into())
                .p(px(8.0))
                .text_size(px(11.0))
                .text_color(theme::danger())
                .child(message)
                .into_any_element(),
        };
        let copy = Button::new(("mongo-builder-copy", tab_id))
            .debug_selector(|| "mongo-builder-copy".into())
            .with_size(gpui_component::Size::XSmall)
            .icon(Icon::new(IconName::Copy).size(px(14.0)))
            .label(t!("mongo_view.copy_find"))
            .compact()
            .ghost()
            .disabled(!ready)
            .on_click(cx.listener(move |this, _, _, cx| this.copy_mongo_builder_query(tab_id, cx)));
        let open = Button::new(("mongo-builder-open-script", tab_id))
            .debug_selector(|| "mongo-builder-open-script".into())
            .with_size(gpui_component::Size::XSmall)
            .label(t!("mongo_view.open_in_script"))
            .compact()
            .ghost()
            .disabled(!ready)
            .on_click(cx.listener(move |this, _, _, cx| this.open_mongo_builder_in_script(tab_id, cx)));
        div()
            .debug_selector(|| "mongo-builder-preview".into())
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .child(div().text_size(px(12.0)).text_color(theme::text()).child(t!("mongo_view.builder_query")))
                    .child(div().flex_1())
                    .child(copy)
                    .child(open),
            )
            .child(
                div()
                    .h(px(150.0))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(theme::border())
                    .child(body),
            )
            .into_any_element()
    }

    pub(in crate::app) fn render_mongo_filter_popover(
        &mut self,
        tab_id: u64,
        error: Option<String>,
        open: bool,
        trigger: Button,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focus = self.view_mut(tab_id).mongo.filter_focus.get_or_insert_with(|| cx.focus_handle()).clone();
        let panel = open.then(|| self.render_mongo_builder_panel(tab_id, error, &focus, window, cx));
        let trigger_focus = focus.clone();
        let trigger = trigger.on_click(cx.listener(move |this, _, window, cx| {
            let field = this.grid(tab_id).column_name(0).unwrap_or("").to_string();
            let mut opened = false;
            if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                runtime.mongo.filter_open = !runtime.mongo.filter_open;
                opened = runtime.mongo.filter_open;
                if runtime.mongo.filter_open {
                    runtime.mongo.ensure_filter_rule(field);
                } else {
                    runtime.mongo.close_filter_menu();
                }
            }
            if opened {
                window.focus(&trigger_focus, cx);
                // The fields and their types, once per tab, from a sample of the documents.
                this.sample_mongo_schema(tab_id, cx);
            }
            this.notify_tab(tab_id, cx);
        }));
        let trigger_bounds = self.view(tab_id).mongo.filter_trigger_bounds.clone();
        let trigger = div()
            .id(("mongo-filter-anchor", tab_id))
            .relative()
            .child(trigger)
            .child(
                gpui::canvas(move |bounds, _, _| *trigger_bounds.borrow_mut() = Some(bounds), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .into_any_element();
        let overlay = panel.and_then(|panel| {
            let bounds = (*self.view(tab_id).mongo.filter_trigger_bounds.borrow())?;
            Some(super::super::window_overlay(
                window,
                div()
                    .debug_selector(|| "mongo-filter-overlay".into())
                    .size_full()
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                                runtime.mongo.filter_open = false;
                                runtime.mongo.close_filter_menu();
                            }
                            this.notify_tab(tab_id, cx);
                        }),
                    )
                    .child(
                        gpui::anchored()
                            .position(Point::new(bounds.left(), bounds.bottom() + px(2.0)))
                            .snap_to_window_with_margin(px(8.0))
                            .child(panel),
                    ),
            ))
        });
        div().child(trigger).children(overlay).into_any_element()
    }

    /// The builder's panel: the rules, the fields, the sort, the skip and limit, the find they make, and Apply.
    fn render_mongo_builder_panel(
        &mut self,
        tab_id: u64,
        error: Option<String>,
        focus: &gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (rules, any, loading) = self
            .workspace
            .runtime(tab_id)
            .map(|runtime| {
                (
                    runtime.mongo.filter_rules.clone(),
                    runtime.mongo.filter_any,
                    matches!(runtime.mongo.schema, crate::mongo_query::MongoSchemaState::Loading),
                )
            })
            .unwrap_or_default();
        let filter = self.render_mongo_group(tab_id, 0, any, &rules, "", 1, window, cx);
        let projection = self.render_mongo_projection(tab_id, window, cx);
        let sort = self.render_mongo_sort(tab_id, window, cx);
        let window_row = self.render_mongo_window(tab_id, window, cx);
        let preview = self.render_mongo_builder_preview(tab_id, cx);
        let reset = Button::new(("mongo-filter-reset", tab_id))
            .with_size(gpui_component::Size::XSmall)
            .label(t!("grid.reset_rules"))
            .tooltip(t!("grid.reset_rules_tooltip"))
            .compact()
            .ghost()
            .h(px(28.0))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.reset_mongo_filter_builder(tab_id, cx);
            }));
        let clear = Button::new(("mongo-filter-clear", tab_id))
            .debug_selector(|| "mongo-filter-clear".into())
            .with_size(gpui_component::Size::XSmall)
            .icon(Icon::new(IconName::Delete).size(px(14.0)))
            .label(t!("grid.clear_filter"))
            .tooltip(t!("grid.clear_filter_tooltip"))
            .compact()
            .ghost()
            .h(px(28.0))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.clear_mongo_filters(tab_id, true, window, cx);
            }));
        let apply = Button::new(("mongo-filter-apply", tab_id))
            .debug_selector(|| "mongo-filter-apply".into())
            .with_size(gpui_component::Size::XSmall)
            .label(t!("grid.apply_filter"))
            .compact()
            .primary()
            .h(px(28.0))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.apply_mongo_filter_rules(tab_id, window, cx);
            }));
        let divider = || div().h(px(1.0)).w_full().bg(theme::border());
        // The panel keeps inside the window: the sections scroll, the header and the footer stay.
        let sections_height = (f32::from(window.viewport_size().height) - 190.0).clamp(160.0, 560.0);
        div()
            .id("mongo-filter-panel")
            .debug_selector(|| "mongo-filter-panel".into())
            // Escape closes the builder: with the panel itself focused (a key press) or from a field
            // inside it that does not use the key (the action).
            .track_focus(focus)
            .key_context("MongoFilterBuilder")
            // A field list that is open takes the key first (it closes), the builder closes on the next one.
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && !gpui_component::GlobalState::is_in_deferred_context(cx) {
                    this.close_mongo_filter_builder(tab_id, window, cx);
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(move |this, _: &gpui_component::input::Escape, window, cx| {
                if gpui_component::GlobalState::is_in_deferred_context(cx) {
                    // The key goes on to the list (its Cancel is the next binding): an action stops here otherwise.
                    cx.propagate();
                } else {
                    this.close_mongo_filter_builder(tab_id, window, cx);
                }
            }))
            .w(px(640.0))
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .debug_selector(|| "mongo-filter-header".into())
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().text_size(px(12.0)).text_color(theme::text()).child(t!("mongo_view.builder_title")))
                            .when(loading, |title| {
                                title.child(
                                    div()
                                        .debug_selector(|| "mongo-filter-schema-loading".into())
                                        .text_size(px(10.0))
                                        .text_color(theme::text_muted())
                                        .child(t!("mongo_view.schema_loading")),
                                )
                            }),
                    )
                    .child(clear),
            )
            // The sections reach into the panel's right padding: their scrollbar lies there, clear of the buttons that
            // end their rows.
            .child(
                div().flex().flex_col().mr(px(-12.0)).child(
                    div()
                        .max_h(px(sections_height))
                        // The official scroll area: the query preview inside it is one too (a plain one would scroll
                        // along with it).
                        .overflow_y_scrollbar()
                        // Holding a gesture rides on the bounce, which is off by default outside macOS, iOS and Android.
                        .scroll_bounce(true)
                        .id(("mongo-filter-sections", tab_id))
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .pr(crate::ui::SCROLLBAR_GUTTER)
                        .child(filter)
                        .child(divider())
                        .child(projection)
                        .child(divider())
                        .child(sort)
                        .child(divider())
                        .child(window_row)
                        .child(divider())
                        .child(preview),
                ),
            )
            .when_some(error, |element, error| {
                element.child(div().debug_selector(|| "mongo-builder-error".into()).text_size(px(10.0)).text_color(theme::danger()).child(error))
            })
            .child(
                div()
                    .debug_selector(|| "mongo-filter-footer".into())
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(4.0))
                    .child(reset)
                    .child(apply),
            )
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .rounded(px(6.0))
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .into_any_element()
    }
}

impl AppRoot {
    /// Closes the filter builder (Escape); the rules stay as they are. The keyboard focus was in its panel,
    /// which is gone now: it goes to the grid, so the keys keep working.
    pub(in crate::app) fn close_mongo_filter_builder(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            if !runtime.mongo.filter_open {
                return;
            }
            runtime.mongo.filter_open = false;
            runtime.mongo.close_filter_menu();
        }
        let in_panel = self.view(tab_id).mongo.filter_focus.as_ref().is_some_and(|panel| panel.contains_focused(window, cx));
        if in_panel {
            self.view_mut(tab_id).grid_focus(cx).focus(window, cx);
        }
        self.notify_tab(tab_id, cx);
    }
}
