// Offscreen visual sweep: every UI scenario (and the capture seeds of the connection tree, Redis, Mongo and
// so on), plus a few scripted interactions, rendered through GPUI's headless Metal renderer with the real
// text system. No desktop session is needed, so it works while the Mac is locked. Dev-only:
//
//   scripts/ui-sweep.sh                       (sets the features and limits, prints the index.html path)
//
// or by hand:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_ui_sweep -- --ignored --nocapture --test-threads=1
//
// Environment:
//   TABLEX_CAPTURE_DIR      absolute output directory (the test is skipped when unset)
//   TABLEX_SWEEP_FILTER     comma list of names, substring match (`history,find-data`)
//   TABLEX_SWEEP_THEMES     `dark,light` (default)
//   TABLEX_SWEEP_FIXTURES   unset: each scenario's default fixture (`sample`); `all`: also populated,
//                           pending-edits, empty, loading, error, narrow, disconnected and states (a failure
//                           on one of those is a warning: not every fixture suits every scenario)
//   TABLEX_SWEEP_SIZES      `1360x860` (default); `1360x860,1000x700,800x600`
//   TABLEX_SWEEP_LOCALE     `en` (default) or `vi`: the language of the whole sweep
//
// Files: `<name>[-<fixture>]-<theme>[-<w>x<h>].png` (full resolution) and `...-small.png` (at most 1500 px
// wide), `index.html`, a contact sheet of the small ones, and `summary.txt`, each job with its PNGs (to split a
// review). A fresh app and window per capture. The test
// binary runs on a temporary data dir (see `test_data.rs`), so the user's connections, history and settings
// are never read or written; scenarios use the fixture service, never the Keychain.
//
// The scripted interactions call the methods behind the app's actions and type text into the focused input (the
// headless context cannot read an element's bounds, so there are no mouse clicks).

// `Duration` and `Instant` come from the `bench_context` module's imports (grid_bench_context.rs).
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Rounds of "run tasks, move the clock, redraw" before a screenshot; the clock moves 25 ms a round (600 ms in
/// all), so the scenarios' timers (100 to 500 ms) fire and the fixtures' 700 ms loading delay does not.
const SWEEP_SETTLE_ROUNDS: usize = 24;
const SWEEP_CLOCK_STEP: Duration = Duration::from_millis(25);

/// A capture in progress: the app in its headless window, and where its PNGs go.
struct SweepCapture {
    cx: gpui::HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    app: gpui::Entity<AppRoot>,
    dir: std::path::PathBuf,
    /// The job's name, the base of its files.
    name: String,
    /// `dark` or `light`.
    theme: &'static str,
    /// `-<w>x<h>` when the sweep runs more than one size, else empty.
    size_tag: String,
    files: Vec<String>,
}

/// Opens the window of a scenario the way the capture tests do: production theme, assets and key bindings,
/// the UI fixture (never the user's data). The one place of this setup for the sweep.
fn open_sweep_app(
    scenario_args: [&str; 4],
    mode: gpui_component::ThemeMode,
    (width, height): (u32, u32),
) -> Result<(gpui::HeadlessAppContext, gpui::AnyWindowHandle, gpui::Entity<AppRoot>), String> {
    let scenario = UiScenario::from_args(["tablex-gpui", scenario_args[0], scenario_args[1], scenario_args[2], scenario_args[3]])?
        .ok_or("no scenario")?;
    let mut cx = gpui::HeadlessAppContext::with_platform(
        // macOS builds it before `main`; Linux has no such constraint.
        MAIN_THREAD_TEXT_SYSTEM.get().cloned().unwrap_or_else(gpui_platform::bench_text_system),
        Arc::new(crate::assets::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(|app| {
        gpui_component::init(app);
        theme::init(app);
        theme::apply(mode, app);
        actions::bind_keys(app);
        app.set_reduce_motion(true);
    });
    let window = cx
        .open_window(gpui::size(gpui::px(width as f32), gpui::px(height as f32)), |window, cx| {
            let view = cx.new(|cx| AppRoot::new_for_scenario(scenario.clone(), cx));
            let root = cx.new(|cx| gpui_component::Root::new(view.clone(), window, cx));
            // What the app does after the first frame (opens a dialog or a tab, ...).
            crate::app::shell::seed_scenario_window(&view, Some(&scenario), window);
            root
        })
        .map_err(|error| format!("the window does not open: {error}"))?;
    let handle: gpui::AnyWindowHandle = window.into();
    let root = window.entity(&cx).map_err(|error| error.to_string())?;
    let app = cx.update(|app| root.read(app).view().clone().downcast::<AppRoot>().expect("AppRoot"));
    Ok((cx, handle, app))
}

impl SweepCapture {
    /// Runs the app's tasks and redraws every window (the second windows of a panel too) until it is still.
    fn settle(&mut self) {
        for _ in 0..SWEEP_SETTLE_ROUNDS {
            self.cx.advance_clock(SWEEP_CLOCK_STEP);
            self.cx.run_until_parked();
            for window in self.cx.update(|app| app.windows()) {
                // Tests have no frame loop: the callbacks of `on_next_frame` (what seeds several scenarios) run here.
                let _ = self.cx.update_window(window, |_, window, app| {
                    window.simulate_next_frame(app);
                    window.refresh();
                });
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `f` on the app, inside its window.
    fn with_app<R>(
        &mut self,
        f: impl FnOnce(&mut AppRoot, &mut gpui::Window, &mut gpui::Context<AppRoot>) -> R,
    ) -> R {
        let app = self.app.clone();
        self.cx
            .update_window(self.handle, |_, window, app_cx| app.update(app_cx, |this, cx| f(this, window, cx)))
            .expect("the window is open")
    }

    /// `f` on the Data Compare tab, inside its window. Not through `with_app`: the tab reads the app (its `access`), which
    /// must not be mid-update.
    fn data_compare_view(&mut self, f: impl FnOnce(&mut crate::app::data_compare::DataCompareView, &mut gpui::Window, &mut gpui::Context<crate::app::data_compare::DataCompareView>)) {
        let view = self.with_app(|this, _, _| this.data_compares.values().next().cloned().expect("a Data Compare tab"));
        self.cx.update_window(self.handle, |_, window, app| view.update(app, |view, cx| f(view, window, cx))).expect("the window is open");
    }

    /// Types `text` into what has the focus, a character at a time.
    fn type_text(&mut self, text: &str) {
        let os = self.cx.update(|app| app.platform_info().os);
        for character in text.chars() {
            let keystroke = gpui::Keystroke::parse_with_os(&character.to_string(), os).expect("a keystroke");
            self.cx.update_window(self.handle, |_, window, app| window.dispatch_keystroke(keystroke, app)).unwrap();
        }
        self.settle();
    }

    /// Writes `window` as `<base>-<theme>[<size>].png` and its `-small.png`.
    fn shot(&mut self, base: &str, window: gpui::AnyWindowHandle) -> Result<(), String> {
        let image = self.cx.capture_screenshot(window).map_err(|error| format!("{base}: no screenshot: {error}"))?;
        let stem = format!("{base}-{}{}", self.theme, self.size_tag);
        image.save(self.dir.join(format!("{stem}.png"))).map_err(|error| format!("{stem}: {error}"))?;
        let small = if image.width() > 1500 {
            let height = (u64::from(image.height()) * 1500 / u64::from(image.width())).max(1) as u32;
            image::imageops::resize(&image, 1500, height, image::imageops::FilterType::CatmullRom)
        } else {
            image
        };
        small.save(self.dir.join(format!("{stem}-small.png"))).map_err(|error| format!("{stem}: {error}"))?;
        self.files.push(stem);
        Ok(())
    }

    /// The app's window as `<base>`, any other (a panel's window of its own) as `<base>-window2`, ...
    fn shot_all(&mut self, base: &str) -> Result<(), String> {
        self.shot(base, self.handle)?;
        let others: Vec<_> = self.cx.update(|app| app.windows()).into_iter().filter(|window| *window != self.handle).collect();
        for (index, window) in others.into_iter().enumerate() {
            self.shot(&format!("{base}-window{}", index + 2), window)?;
        }
        Ok(())
    }
}

type SweepScript = fn(&mut SweepCapture) -> Result<(), String>;

/// One thing to render: a scenario and fixture (plus capture seeds), and optionally what to do in it first.
struct SweepJob {
    name: String,
    scenario: &'static str,
    fixture: &'static str,
    /// Capture seeds (`TABLEX_SEED_*`), set for this capture only.
    seeds: &'static [(&'static str, &'static str)],
    script: Option<SweepScript>,
    /// Whether a render error fails the test (the default fixture of a scenario) or is a warning.
    required: bool,
}

/// A scenario variant: its job name, the scenario it runs and the environment of the seed.
type SweepSeed = (&'static str, &'static str, &'static [(&'static str, &'static str)]);

/// Scenario variants that the scenario flags alone do not reach: the capture seeds the binary reads.
const SWEEP_SEEDS: &[SweepSeed] = &[
    ("connection-tree-colors", "connection-tree", &[("TABLEX_SEED_CONNECTION_TREE", "1")]),
    ("schema-compare", "connection-tree", &[("TABLEX_SEED_SCHEMA_COMPARE", "1")]),
    ("find-data", "connection-tree", &[("TABLEX_SEED_FIND_DATA", "1")]),
    ("readme-assistant", "showcase", &[("TABLEX_SEED_SHOWCASE", "assistant")]),
    ("showcase-charts", "showcase", &[("TABLEX_SEED_SHOWCASE", "charts")]),
    ("readme-mongodb", "showcase", &[("TABLEX_SEED_SHOWCASE", "mongodb")]),
    ("readme-diagram", "showcase", &[("TABLEX_SEED_SHOWCASE", "diagram")]),
    ("access-notice", "assistant", &[("TABLEX_SEED_ACCESS_NOTICE", "1")]),
    ("mongo-aggregate-text", "mongo-grid", &[("TABLEX_SEED_AGGREGATE", "text")]),
    ("mongo-aggregate-stages", "mongo-grid", &[("TABLEX_SEED_AGGREGATE", "stages")]),
    ("mongo-aggregate-write", "mongo-grid", &[("TABLEX_SEED_AGGREGATE", "write")]),
    ("mongo-script", "mongo-grid", &[("TABLEX_SEED_SCRIPT", "1")]),
    ("v019-run-split-button", "mongo-grid", &[("TABLEX_SEED_SCRIPT", "1")]),
    ("redis-hash", "redis", &[("TABLEX_SEED_REDIS", "hash")]),
    ("redis-string", "redis", &[("TABLEX_SEED_REDIS", "string")]),
    ("redis-console", "redis", &[("TABLEX_SEED_REDIS", "console")]),
    ("redis-confirm", "redis", &[("TABLEX_SEED_REDIS", "confirm")]),
    ("properties-review", "table-properties-edit", &[("TABLEX_SEED_PROPERTIES", "review")]),
    ("properties-type", "table-properties-edit", &[("TABLEX_SEED_PROPERTIES", "type")]),
    ("properties-indexes", "table-properties-edit", &[("TABLEX_SEED_PROPERTIES", "indexes")]),
    ("properties-foreign-keys", "table-properties-edit", &[("TABLEX_SEED_PROPERTIES", "foreign-keys")]),
    ("diagram-draft", "table-diagram", &[("TABLEX_SEED_DIAGRAM", "draft")]),
    ("diagram-legacy", "database-diagram", &[("TABLEX_SEED_DIAGRAM", "legacy")]),
    ("ssh-profile-picker", "new-connection", &[("TABLEX_SEED_TUNNEL", "ok")]),
    ("ssh-profile-open", "new-connection", &[("TABLEX_SEED_TUNNEL", "ok")]),
    ("ssh-profile-linked", "new-connection", &[("TABLEX_SEED_TUNNEL", "ok")]),
    ("tls-postgres", "new-connection", &[("TABLEX_SEED_TLS", "postgres")]),
    ("tls-mysql", "new-connection", &[("TABLEX_SEED_TLS", "mysql")]),
    ("tls-mongodb", "new-connection", &[("TABLEX_SEED_TLS", "mongodb")]),
    ("tls-postgres-error", "new-connection", &[("TABLEX_SEED_TLS", "postgres-error")]),
    ("tunnel-test", "new-connection", &[("TABLEX_SEED_TUNNEL", "test")]),
    ("tunnel-chain", "new-connection", &[("TABLEX_SEED_TUNNEL", "test,chain")]),
    ("missing-driver-asking", "missing-driver", &[("TABLEX_SEED_MISSING_DRIVER", "postgresql,asking")]),
    ("missing-driver-connecting", "missing-driver", &[("TABLEX_SEED_MISSING_DRIVER", "postgresql,connecting")]),
    ("driver-manager-extra", "driver-manager", &[("TABLEX_SEED_EXTRA_DRIVERS", "1")]),
    ("v018b-db2-driver-manager", "driver-manager", &[("TABLEX_SEED_EXTRA_DRIVERS", "1")]),
    ("v018b-db2-driver-manager-search", "driver-manager", &[("TABLEX_SEED_EXTRA_DRIVERS", "1"), ("TABLEX_SEED_DM_QUERY", "db2")]),
    ("shell-addon-installed", "driver-manager", &[("TABLEX_SEED_SHELL_ADDON", "installed")]),
    ("shell-addon-update", "driver-manager", &[("TABLEX_SEED_SHELL_ADDON", "update")]),
    ("shell-addon-needs-driver", "driver-manager", &[("TABLEX_SEED_SHELL_ADDON", "needs-driver")]),
    ("dm-all-tool-update", "driver-manager", &[("TABLEX_SEED_TOOL_UPDATE", "1")]),
    ("dm-all-search-tool", "driver-manager", &[("TABLEX_SEED_TOOL_UPDATE", "1"), ("TABLEX_SEED_DM_QUERY", "mcp")]),
    ("dm-updates-tool-update", "driver-manager", &[("TABLEX_SEED_TOOL_UPDATE", "1"), ("TABLEX_SEED_DM_FILTER", "updates")]),
    ("dm-tools-tool-update", "driver-manager", &[("TABLEX_SEED_TOOL_UPDATE", "1"), ("TABLEX_SEED_DM_FILTER", "tools")]),
    ("updates-install-available", "updates", &[("TABLEX_SEED_UPDATE", "available")]),
    ("updates-install-downloading", "updates", &[("TABLEX_SEED_UPDATE", "downloading")]),
    ("updates-install-ready", "updates", &[("TABLEX_SEED_UPDATE", "ready")]),
    ("updates-install-ready-toast", "updates", &[("TABLEX_SEED_UPDATE", "toast")]),
];

/// The scripted interactions: the cases that broke lately. `(name, scenario, fixture, script)`.
const SWEEP_SCRIPTS: &[(&str, &str, &str, SweepScript)] = &[
    ("diagram-named", "database-diagram", "populated", |c| sweep_named_diagram(c, "tables")),
    ("diagram-named-empty", "database-diagram", "populated", |c| sweep_named_diagram(c, "empty")),
    ("diagram-named-selected", "database-diagram", "populated", |c| sweep_named_diagram(c, "selected")),
    ("diagram-named-menu", "database-diagram", "populated", |c| sweep_named_diagram(c, "menu")),
    ("diagrams-list", "database-diagram", "populated", |c| sweep_named_diagram(c, "list")),
    ("diagram-name-new", "database-diagram", "populated", |c| sweep_named_diagram(c, "new")),
    ("diagram-name-taken", "database-diagram", "populated", |c| sweep_named_diagram(c, "taken")),
    ("grid-drag-rows", "result-grid", "populated", |c| sweep_grid_drag(c, true)),
    ("grid-drag-rows-mongo", "mongo-grid", "populated", |c| sweep_grid_drag(c, true)),
    ("grid-drag-footer", "result-grid", "populated", |c| sweep_grid_drag(c, false)),
    ("grid-drag-footer-mongo", "mongo-grid", "populated", |c| sweep_grid_drag(c, false)),
    ("related-rows", "connection-tree", "sample", |c| sweep_related_rows(c, CellDetailPlacement::Right, false)),
    ("related-rows-bottom", "connection-tree", "sample", |c| sweep_related_rows(c, CellDetailPlacement::Bottom, false)),
    ("related-rows-production", "connection-tree", "sample", |c| sweep_related_rows(c, CellDetailPlacement::Right, true)),
    ("value-panel-right", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Right)),
    ("value-panel-bottom", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Bottom)),
    ("value-panel-popup", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Popup)),
    ("value-panel-window", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Window)),
    ("value-panel-tab", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Tab)),
    ("panel-drag-right", "result-grid", "populated", |c| sweep_panel_drag(c, (1250.0, 420.0))),
    ("panel-drag-tab", "result-grid", "populated", |c| sweep_panel_drag(c, (950.0, 92.0))),
    ("value-panel-convert", "mongo-grid", "populated", sweep_value_panel_convert),
    ("map-value-panel", "result-grid", "populated", sweep_map_value_panel),
    ("map-result", "result-grid", "populated", |c| sweep_map_result(c, false)),
    ("map-result-hover", "result-grid", "populated", |c| sweep_map_result(c, true)),
    ("map-result-dense", "result-grid", "populated", sweep_map_dense),
    ("history-place-right", "query-history", "sample", |c| sweep_history_place(c, crate::settings::HistoryDetailPlace::Right)),
    ("history-place-bottom", "query-history", "sample", |c| sweep_history_place(c, crate::settings::HistoryDetailPlace::Bottom)),
    ("history-place-popup", "query-history", "sample", |c| sweep_history_place(c, crate::settings::HistoryDetailPlace::Popup)),
    ("history-place-window", "query-history", "sample", |c| sweep_history_place(c, crate::settings::HistoryDetailPlace::Window)),
    ("tasks-tab", "result-grid", "populated", |c| sweep_tasks(c, false)),
    ("tasks-dialog", "result-grid", "populated", |c| sweep_tasks(c, true)),
    ("error-log-bottom", "result-grid", "populated", |c| sweep_error_log(c, crate::settings::ErrorLogPlace::Bottom)),
    ("error-log-right", "result-grid", "populated", |c| sweep_error_log(c, crate::settings::ErrorLogPlace::Right)),
    ("error-log-popup", "result-grid", "populated", |c| sweep_error_log(c, crate::settings::ErrorLogPlace::Popup)),
    ("command-palette-cai-dat", "showcase", "showcase", sweep_palette_cai_dat),
    ("sidebar-active-only", "connection-tree", "states", sweep_sidebar_active_only),
    ("sidebar-link-editor", "connection-tree", "sample", sweep_sidebar_link_editor),
    ("v028-query-error", "result-grid", "error", |c| sweep_v028_query_error(c, false)),
    ("v028-query-error-details", "result-grid", "error", |c| sweep_v028_query_error(c, true)),
    ("v028-stage-views", "mongo-grid", "sample", sweep_v028_stage_views),
    ("sidebar-narrow", "connection-tree", "sample", sweep_sidebar_narrow),
    ("navigator-bulk-menu", "connection-tree", "sample", |c| sweep_navigator_menu(c, NavigatorMenu::Bulk)),
    ("navigator-bulk-menu-mysql", "connection-tree", "sample", |c| sweep_navigator_menu(c, NavigatorMenu::BulkMysql)),
    ("navigator-oracle", "connection-tree", "sample", sweep_oracle_navigator),
    ("explain-oracle-plan", "result-grid", "sample", sweep_oracle_explain),
    ("navigator-maintenance-menu", "connection-tree", "sample", |c| sweep_navigator_menu(c, NavigatorMenu::Maintenance)),
    ("navigator-table-menu", "connection-tree", "sample", |c| sweep_navigator_menu(c, NavigatorMenu::Table)),
    ("navigator-connection-menu", "connection-tree", "sample", |c| sweep_navigator_menu(c, NavigatorMenu::Connection)),
    ("navigator-mongo-collection-menu", "connection-tree", "sample", sweep_mongo_collection_menu),
    ("navigator-column-menu", "connection-tree", "sample", |c| sweep_navigator_menu(c, NavigatorMenu::Column)),
    ("navigator-schema-menu", "connection-tree", "sample", |c| sweep_navigator_menu(c, NavigatorMenu::Schema)),
    ("navigator-bulk-drop-review", "connection-tree", "sample", sweep_bulk_drop_review),
    ("navigator-duplicate-dialog", "connection-tree", "sample", sweep_duplicate_dialog),
    ("navigator-mongo-indexes", "connection-tree", "sample", sweep_mongo_indexes),
    ("navigator-pg-extensions", "connection-tree", "sample", sweep_pg_extensions),
    ("navigator-transfer-drop", "connection-tree", "sample", sweep_transfer_drop),
    ("export-format-parquet", "connection-tree", "sample", |c| sweep_export_format(c, crate::app::data_transfer::sink::FileFormat::Parquet(engine_export::ParquetCompression::None))),
    ("export-format-xml", "connection-tree", "sample", |c| sweep_export_format(c, crate::app::data_transfer::sink::FileFormat::Xml)),
    ("settings-ask-every-change", "settings-ai", "sample", |c| sweep_settings_search(c, "ai.agent_changes", "Ask before agent changes")),
    ("v019-agent-changes-settings", "settings-ai", "sample", |c| sweep_settings_search(c, "ai.agent_changes", "Ask before agent changes")),
    ("v019-agent-approvals-where", "settings-ai", "sample", |c| sweep_settings_dropdown(c, "ai.approvals_in", "Ask for agent approvals")),
    ("v019-agent-changes-type", "settings", "sample", sweep_v019_changes_type),
    ("v019-agent-changes-overrides", "connection-overrides", "sample", sweep_v019_changes_overrides),
    ("v019-agent-changes-folder", "connection-tree", "sample", sweep_v019_changes_folder),
    ("v028-settings-drivers", "settings-ai", "sample", |c| sweep_settings_page(c, super::settings_view::Page::Drivers)),
    ("v028-settings-ssh", "settings-ai", "sample", |c| sweep_settings_page(c, super::settings_view::Page::SshProfiles)),
    ("v028-settings-snippets", "settings-ai", "sample", |c| sweep_settings_page(c, super::settings_view::Page::Snippets)),
    ("v028-settings-about", "settings-ai", "sample", |c| sweep_settings_page(c, super::settings_view::Page::About)),
    ("v028-settings-types", "settings-ai", "sample", sweep_settings_types),
    ("settings-map-tiles", "settings-ai", "sample", |c| sweep_settings_jump(c, "results.map_osm_tiles")),
    ("master-password-settings", "settings-ai", "sample", |c| sweep_master_password(c, SweepVault::Settings)),
    ("master-password-enable", "settings-ai", "sample", |c| sweep_master_password(c, SweepVault::Enable)),
    ("master-password-unlock", "connection-tree", "sample", |c| sweep_master_password(c, SweepVault::Unlock)),
    ("master-password-unlock-wrong", "connection-tree", "sample", |c| sweep_master_password(c, SweepVault::UnlockWrong)),
    ("command-palette-initials", "showcase", "showcase", sweep_palette_initials),
    ("navigator-type-ahead", "connection-tree", "sample", sweep_type_ahead),
    ("navigator-schema-rename", "connection-tree", "sample", |c| sweep_schema_dialog(c, false)),
    ("navigator-schema-drop", "connection-tree", "sample", |c| sweep_schema_dialog(c, true)),
    ("mongo-view-switch", "mongo-grid", "sample", sweep_mongo_view_switch),
    ("mongo-query-builder", "mongo-grid", "populated", sweep_mongo_query_builder),
    ("grid-hscroll-mongo", "mongo-grid", "populated", sweep_grid_hscroll),
    ("grid-hscroll-sql", "result-grid", "populated", sweep_grid_hscroll),
    ("grid-null-share", "result-grid", "populated", sweep_null_share),
    ("grid-pinned-hscroll-resize", "result-grid", "populated", sweep_grid_pinned_resize),
    ("grid-copy-menu", "result-grid", "populated", |c| sweep_copy_menu(c, &[])),
    ("grid-copy-menu-as", "result-grid", "populated", |c| sweep_copy_menu(c, &[("down", 4), ("right", 1), ("down", 3)])),
    ("grid-copy-menu-as-sql", "result-grid", "populated", |c| sweep_copy_menu(c, &[("down", 5), ("right", 1), ("down", 1)])),
    ("grid-copy-menu-default", "result-grid", "populated", |c| sweep_copy_menu(c, &[("down", 7)])),
    ("grid-cell-menu-top", "result-grid", "populated", |c| sweep_cell_menu(c, false)),
    ("grid-cell-menu-bottom", "result-grid", "populated", |c| sweep_cell_menu(c, true)),
    ("grid-rows-menu", "result-grid", "populated", |c| sweep_rows_menu(c, &[])),
    ("grid-rows-menu-sort", "result-grid", "populated", |c| sweep_rows_menu(c, &[("down", 10), ("right", 1)])),
    ("grid-rows-bulk-edit", "result-grid", "populated", |c| sweep_rows_menu(c, &[("down", 4), ("enter", 1)])),
    ("grid-rows-menu-mongo", "mongo-grid", "populated", |c| sweep_rows_menu(c, &[])),
    ("grid-clone-staged", "result-grid", "populated", |c| sweep_clone_row(c, CloneSweep::Staged)),
    ("grid-clone-applied", "result-grid", "populated", |c| sweep_clone_row(c, CloneSweep::Applied)),
    ("grid-add-row-staged", "result-grid", "populated", |c| sweep_clone_row(c, CloneSweep::Added)),
    ("grid-clone-blocked-menu", "result-grid", "populated", |c| sweep_clone_row(c, CloneSweep::Blocked)),
    ("grid-copy-menu-mongo", "mongo-grid", "populated", |c| sweep_copy_menu(c, &[])),
    ("data-compare", "connection-tree", "sample", |c| sweep_data_compare(c, true)),
    ("data-compare-options", "connection-tree", "sample", |c| sweep_data_compare(c, false)),
    ("data-compare-tables", "connection-tree", "sample", |c| sweep_data_compare_many(c, false)),
    ("data-compare-tables-script", "connection-tree", "sample", |c| sweep_data_compare_many(c, true)),
    ("data-compare-queries", "connection-tree", "sample", sweep_data_compare_queries),
    ("connection-url", "new-connection", "sample", sweep_connection_url),
    ("connection-presets", "new-connection", "sample", sweep_connection_presets),
    ("connection-driver-missing", "driver-manager", "sample", sweep_connection_driver_missing),
    ("sponsor-links", "connection-tree", "sample", sweep_sponsor_links),
    ("process-list-blocking-tree", "connection-tree", "sample", |c| sweep_process_list(c, "tree")),
    ("process-list-locks", "connection-tree", "sample", |c| sweep_process_list(c, "locks")),
    ("dashboards-view", "connection-tree", "sample", |c| sweep_dashboards(c, "view")),
    ("dashboards-edit", "connection-tree", "sample", |c| sweep_dashboards(c, "edit")),
    ("dashboards-widget-editor", "connection-tree", "sample", |c| sweep_dashboards(c, "widget-editor")),
    ("partitions-tree", "connection-tree", "sample", |c| sweep_partitions(c, "tree")),
    ("partitions-properties", "connection-tree", "sample", |c| sweep_partitions(c, "properties")),
    ("partitions-attach", "connection-tree", "sample", |c| sweep_partitions(c, "attach")),
    ("partitions-detach", "connection-tree", "sample", |c| sweep_partitions(c, "detach")),
    ("gridfs-text", "connection-tree", "sample", |c| sweep_gridfs(c, "text")),
    ("gridfs-image", "connection-tree", "sample", |c| sweep_gridfs(c, "image")),
    ("gridfs-selection", "connection-tree", "sample", |c| sweep_gridfs(c, "selection")),
    ("gridfs-needs-driver", "connection-tree", "sample", |c| sweep_gridfs(c, "needs-driver")),
    ("redis-slowlog", "redis", "sample", |c| sweep_redis_panel(c, "slowlog")),
    ("redis-pubsub-empty", "redis", "sample", |c| sweep_redis_panel(c, "pubsub-empty")),
    ("redis-pubsub", "redis", "sample", |c| sweep_redis_panel(c, "pubsub")),
    ("dashboard-postgres", "connection-tree", "sample", |c| sweep_dashboard(c, "postgres")),
    ("dashboard-postgres-gaps", "connection-tree", "sample", |c| sweep_dashboard(c, "gaps")),
    ("dashboard-redis", "redis", "sample", |c| sweep_dashboard(c, "redis")),
    ("v019-dashboard-mssql", "connection-tree", "sample", |c| sweep_dashboard(c, "mssql")),
    ("v019-dashboard-oracle", "connection-tree", "sample", |c| sweep_dashboard(c, "oracle")),
    ("v022-dashboard-replication-mongo", "connection-tree", "sample", |c| sweep_dashboard_replication(c, true)),
    ("v022-dashboard-replication-postgres", "connection-tree", "sample", |c| sweep_dashboard_replication(c, false)),
    ("v019-processes-mongo", "connection-tree", "sample", |c| sweep_processes(c, false)),
    ("v019-processes-redis", "redis", "sample", |c| sweep_processes(c, true)),
    ("v019-redis-mode-select", "redis", "sample", |c| sweep_v019_redis_mode(c, 0)),
    ("v019-redis-mode-sentinel", "redis", "sample", |c| sweep_v019_redis_mode(c, 1)),
    ("v019-redis-mode-cluster", "redis", "sample", |c| sweep_v019_redis_mode(c, 2)),
    ("v019-redis-cluster-keys", "redis", "sample", sweep_v019_redis_cluster_keys),
    ("v019-redis-cluster-processes", "redis", "sample", sweep_v019_redis_cluster_processes),
    ("v019-redis-cluster-slowlog", "redis", "sample", |c| sweep_redis_panel(c, "slowlog-cluster")),
    ("file-changed", "connection-tree", "sample", |c| sweep_file_changed(c, false)),
    ("file-missing", "connection-tree", "sample", |c| sweep_file_changed(c, true)),
    ("mock-data-columns", "connection-tree", "sample", |c| sweep_mock_data(c, "columns", false)),
    ("mock-data-settings", "connection-tree", "sample", |c| sweep_mock_data(c, "settings", false)),
    ("mock-data-run", "connection-tree", "sample", |c| sweep_mock_data(c, "run", false)),
    ("mock-data-production", "connection-tree", "sample", |c| sweep_mock_data(c, "settings", true)),
    ("profile-whole", "connection-tree", "sample", |c| sweep_profile(c, "whole")),
    ("profile-sample", "connection-tree", "sample", |c| sweep_profile(c, "sample")),
    ("profile-reading", "connection-tree", "sample", |c| sweep_profile(c, "reading")),
    ("profile-date", "connection-tree", "sample", |c| sweep_profile(c, "date")),
    ("profile-failed", "connection-tree", "sample", |c| sweep_profile(c, "failed")),
    ("mongo-backup-source", "connection-tree", "sample", |c| sweep_mongo_backup(c, "source")),
    ("mongo-backup-settings", "connection-tree", "sample", |c| sweep_mongo_backup(c, "settings")),
    ("mongo-restore-settings", "connection-tree", "sample", |c| sweep_mongo_backup(c, "restore")),
    ("mongo-restore-summary", "connection-tree", "sample", |c| sweep_mongo_backup(c, "summary")),
    ("query-builder-empty", "connection-tree", "sample", |c| sweep_query_builder(c, "empty")),
    ("query-builder-joins", "connection-tree", "sample", |c| sweep_query_builder(c, "joins")),
    ("query-builder-grid", "connection-tree", "sample", |c| sweep_query_builder(c, "grid")),
    ("query-builder-results", "connection-tree", "sample", |c| sweep_query_builder(c, "results")),
    ("query-builder-self-join", "connection-tree", "sample", |c| sweep_query_builder(c, "self-join")),
    ("data-dictionary-sql", "connection-tree", "sample", |c| sweep_data_dictionary(c, false)),
    ("data-dictionary-mongo", "connection-tree", "sample", |c| sweep_data_dictionary(c, true)),
    ("ssh-profiles-page", "connection-tree", "sample", sweep_ssh_profiles_page),
    ("fk-nav-menu", "connection-tree", "sample", sweep_fk_nav),
    ("compare-values", "connection-tree", "sample", |c| sweep_compare_values(c, false, false)),
    ("compare-values-unified", "connection-tree", "sample", |c| sweep_compare_values(c, true, false)),
    ("compare-values-bottom", "connection-tree", "sample", |c| sweep_compare_values(c, true, true)),
    ("compare-delta-dates", "connection-tree", "sample", |c| sweep_compare_delta(c, 4, None)),
    ("compare-delta-time", "connection-tree", "sample", |c| sweep_compare_delta(c, 4, Some("2024-10-05 13:27:35"))),
    ("compare-delta-numbers", "connection-tree", "sample", |c| sweep_compare_delta(c, 5, None)),
    ("compare-identical", "connection-tree", "sample", |c| sweep_compare_delta(c, 4, Some("2024-10-04"))),
    ("compare-original", "connection-tree", "sample", sweep_compare_original),
    ("compare-marked", "connection-tree", "sample", sweep_compare_marked),
    ("footer-span", "connection-tree", "sample", sweep_footer_span),
    ("virtual-keys-dialog", "connection-tree", "sample", |c| sweep_virtual_keys(c, "dialog")),
    ("virtual-keys-dialog-foreign", "connection-tree", "sample", |c| sweep_virtual_keys(c, "foreign")),
    ("virtual-keys-grid", "connection-tree", "sample", |c| sweep_virtual_keys(c, "grid")),
    ("virtual-keys-apply", "connection-tree", "sample", |c| sweep_virtual_keys(c, "apply")),
    ("time-zone-convert", "mongo-grid", "populated", |c| sweep_time_zone(c, "convert")),
    ("time-zone-column", "result-grid", "populated", |c| sweep_time_zone(c, "column")),
    ("time-zone-grid", "mongo-grid", "populated", |c| sweep_time_zone(c, "grid")),
    ("tab-hover", "mongo-grid", "populated", sweep_tab_hover),
    ("time-zone-settings", "settings-ai", "sample", |c| sweep_settings_jump(c, "results.datetime_zone")),
    ("time-zone-session", "new-connection", "sample", |c| sweep_time_zone_connection(c, crate::connection_dialog::ConfigTab::Advanced)),
    ("time-zone-override", "new-connection", "sample", |c| sweep_time_zone_connection(c, crate::connection_dialog::ConfigTab::Overrides)),
    ("project-trusted", "connection-tree", "sample", |c| sweep_project(c, "trusted")),
    ("project-header-menu", "connection-tree", "sample", |c| sweep_project(c, "header-menu")),
    ("project-untrusted", "connection-tree", "sample", |c| sweep_project(c, "untrusted")),
    ("project-untrusted-menu", "connection-tree", "sample", |c| sweep_project(c, "untrusted-menu")),
    ("project-read-only", "connection-tree", "sample", |c| sweep_project(c, "read-only")),
    ("project-commit-dialog", "connection-tree", "sample", |c| sweep_project(c, "commit")),
    ("project-commit-dialog-many", "connection-tree", "sample", |c| sweep_project(c, "commit-many")),
    ("project-connection-menu", "connection-tree", "sample", |c| sweep_project(c, "connection-menu")),
    ("project-connection-menu-remove", "connection-tree", "sample", |c| sweep_project(c, "project-connection-menu")),
    ("project-query-tab", "connection-tree", "sample", |c| sweep_project(c, "query-tab")),
    ("project-connect-error", "connection-tree", "sample", |c| sweep_project(c, "connect-error")),
    ("project-welcome", "connection-tree", "sample", |c| sweep_project(c, "welcome")),
    ("v019-aggregate-stages-wide", "mongo-grid", "sample", sweep_v019_stages_wide),
    ("v019-aggregate-focus", "mongo-grid", "sample", sweep_v019_focus),
    ("v019-aggregate-completion", "mongo-grid", "sample", sweep_v019_completion),
    ("v019-aggregate-stage-menu", "mongo-grid", "sample", sweep_v019_stage_menu),
    ("v021-aggregate-stage-list-narrow", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1000.0, "list", "auto")),
    ("v021-aggregate-stage-json-wide", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1900.0, "json", "auto")),
    ("v021-aggregate-stage-json-narrow", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1000.0, "json", "auto")),
    ("v021-aggregate-stage-table-wide", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1900.0, "table", "auto")),
    ("v021-aggregate-stage-table-narrow", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1000.0, "table", "auto")),
    ("v021-aggregate-stage-place-below", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1900.0, "table", "below")),
    ("v021-aggregate-stage-place-right", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1000.0, "table", "right")),
    ("v021-aggregate-stage-window", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1500.0, "table", "window")),
    ("v021-aggregate-stage-window-json", "mongo-grid", "sample", |c| sweep_v021_stage_output(c, 1500.0, "json", "window")),
    ("v019-script-open-in-aggregate", "mongo-grid", "sample", sweep_v019_script_open_in_aggregate),
    ("aggregate-text-preview", "mongo-grid", "sample", |c| sweep_aggregate_text(c, false)),
    ("aggregate-text-results", "mongo-grid", "sample", |c| sweep_aggregate_text(c, true)),
    ("aggregate-text-lost", "mongo-grid", "sample", |c| sweep_aggregate_lost(c, crate::aggregate::EditorMode::Text)),
    ("aggregate-stages-lost", "mongo-grid", "sample", |c| sweep_aggregate_lost(c, crate::aggregate::EditorMode::Stages)),
    ("v018-editor-menu", "connection-tree", "sample", |c| sweep_v018_editor_menu(c, false)),
    ("v018-editor-menu-text", "connection-tree", "sample", |c| sweep_v018_editor_menu(c, true)),
    ("v018-snippets-page", "connection-tree", "sample", |c| sweep_v018_snippets(c, false)),
    ("v018-snippet-dialog", "connection-tree", "sample", |c| sweep_v018_snippets(c, true)),
    ("v018-completion-snippet", "connection-tree", "sample", sweep_v018_completion),
    ("v018-unknown-column", "connection-tree", "sample", |c| sweep_v018_unknown(c, true)),
    ("v018-unknown-table", "connection-tree", "sample", |c| sweep_v018_unknown(c, false)),
    ("v018-format-error", "connection-tree", "sample", sweep_v018_format_error),
    ("v018-view-as-timestamp", "result-grid", "populated", |c| sweep_v018_view_as(c, 0, Some(crate::cell_value::ConvertKind::UnixTimestamp))),
    ("v018-view-as-json", "result-grid", "populated", |c| sweep_v018_view_as(c, 1, Some(crate::cell_value::ConvertKind::JsonPretty))),
    ("v018-view-as-image", "result-grid", "populated", |c| sweep_v018_view_as(c, 2, Some(crate::cell_value::ConvertKind::Base64ToImage))),
    ("v018-timing-tooltip", "connection-tree", "sample", sweep_v018_timing),
    ("v018-header-comment", "connection-tree", "sample", |c| sweep_v018_comments(c, false)),
    ("v018-filter-comment", "connection-tree", "sample", |c| sweep_v018_comments(c, true)),
    ("v018-chart-other", "result-grid", "populated", sweep_v018_chart_other),
    ("v018-redis-filter", "redis", "sample", sweep_v018_redis_filter),
    ("v018-redis-download", "redis", "sample", sweep_v018_redis_download),
    ("v018-export-menu", "connection-tree", "sample", sweep_v018_export_menu),
    ("v018-settings-xlsx", "settings-ai", "sample", |c| sweep_v018_settings_scrolled(c, "results.export_xlsx_sql_sheet")),
    ("v018b-multirun-tree", "connection-tree", "sample", |c| sweep_v018b_multi_run(c, "tree")),
    ("v018b-multirun-mix", "connection-tree", "sample", |c| sweep_v018b_multi_run(c, "mix")),
    ("v018b-multirun-tx", "connection-tree", "sample", |c| sweep_v018b_multi_run(c, "tx")),
    ("v018b-multirun-confirm", "connection-tree", "sample", |c| sweep_v018b_multi_run(c, "confirm")),
    ("v018b-deps-table", "connection-tree", "sample", |c| sweep_v018b_deps(c, false)),
    ("v018b-deps-column", "connection-tree", "sample", |c| sweep_v018b_deps(c, true)),
    ("v018b-gencode", "connection-tree", "sample", sweep_v018b_gencode),
    ("v018b-quick-preview-hover", "connection-tree", "sample", |c| sweep_v018b_quick_preview(c, false)),
    ("v018b-quick-preview-space", "connection-tree", "sample", |c| sweep_v018b_quick_preview(c, true)),
    ("v018b-db2-picker", "new-connection", "sample", |c| sweep_v018b_db2_dialog(c, false)),
    ("v018b-db2-form", "new-connection", "sample", |c| sweep_v018b_db2_dialog(c, true)),
    ("v018b-db2-sidebar", "connection-tree", "sample", |c| sweep_v018b_db2_sidebar(c, false)),
    ("v018b-db2-palette", "connection-tree", "sample", |c| sweep_v018b_db2_sidebar(c, true)),
    ("v023-trino-picker", "new-connection", "sample", |c| sweep_v023_trino_dialog(c, false)),
    ("v023-trino-form", "new-connection", "sample", |c| sweep_v023_trino_dialog(c, true)),
    ("v023-trino-tunnel-password", "new-connection", "sample", sweep_v023_trino_tunnel_password),
    ("v023-trino-sidebar", "connection-tree", "sample", sweep_v023_trino_sidebar),
    ("v023-trino-grid", "result-grid", "populated", sweep_v023_trino_grid),
    ("v023-trino-explain", "result-grid", "sample", sweep_v023_trino_explain),
    ("v023-trino-processes", "connection-tree", "sample", sweep_v023_trino_processes),
    ("v024-cassandra-picker", "new-connection", "sample", |c| sweep_v024_cassandra_dialog(c, "cassandra", false)),
    ("v024-scylladb-picker", "new-connection", "sample", |c| sweep_v024_cassandra_dialog(c, "scylladb", false)),
    ("v024-cassandra-form", "new-connection", "sample", |c| sweep_v024_cassandra_dialog(c, "cassandra", true)),
    ("v024-scylladb-form", "new-connection", "sample", |c| sweep_v024_cassandra_dialog(c, "scylladb", true)),
    ("v024-cassandra-sidebar", "connection-tree", "sample", sweep_v024_cassandra_sidebar),
    ("v024-cassandra-grid", "result-grid", "populated", sweep_v024_cassandra_grid),
    ("connection-dynamodb", "new-connection", "sample", sweep_connection_dynamodb),
    ("dynamodb-grid", "result-grid", "populated", sweep_dynamodb_grid),
    ("v024-cassandra-editing", "result-grid", "pending-edits", sweep_v024_cassandra_editing),
    ("connection-spanner", "new-connection", "sample", sweep_connection_spanner),
    ("spanner-sidebar", "connection-tree", "sample", sweep_spanner_sidebar),
    ("spanner-grid", "result-grid", "populated", sweep_spanner_grid),
    ("spanner-structure", "connection-tree", "sample", sweep_spanner_structure),
    ("spanner-plan", "result-grid", "sample", sweep_spanner_plan),
    ("v024-elasticsearch-picker", "new-connection", "sample", |c| sweep_v024_search_dialog(c, "elasticsearch", false)),
    ("v024-opensearch-picker", "new-connection", "sample", |c| sweep_v024_search_dialog(c, "opensearch", false)),
    ("v024-elasticsearch-form", "new-connection", "sample", |c| sweep_v024_search_dialog(c, "elasticsearch", true)),
    ("v024-opensearch-form", "new-connection", "sample", |c| sweep_v024_search_dialog(c, "opensearch", true)),
    ("v024-elasticsearch-sidebar", "connection-tree", "sample", sweep_v024_search_sidebar),
    ("v024-elasticsearch-grid", "result-grid", "populated", sweep_v024_search_grid),
    ("v024-elasticsearch-editing", "result-grid", "pending-edits", sweep_v024_search_editing),
    ("v024-elasticsearch-console", "result-grid", "populated", sweep_v024_search_console),
    ("v025-kafka-picker", "new-connection", "sample", |c| sweep_v025_kafka_dialog(c, false)),
    ("v025-kafka-form", "new-connection", "sample", |c| sweep_v025_kafka_dialog(c, true)),
    ("v025-kafka-sidebar", "connection-tree", "sample", sweep_v025_kafka_sidebar),
    ("v025-kafka-messages", "result-grid", "populated", sweep_v025_kafka_messages),
    ("v025-kafka-command", "result-grid", "populated", sweep_v025_kafka_command),
    ("showcase-kafka", "result-grid", "populated", sweep_showcase_kafka),
    ("showcase-spanner", "result-grid", "populated", sweep_showcase_spanner),
    ("v025-nats-picker", "new-connection", "sample", |c| sweep_v025_nats_dialog(c, false)),
    ("v025-nats-form", "new-connection", "sample", |c| sweep_v025_nats_dialog(c, true)),
    ("v025-nats-sidebar", "connection-tree", "sample", sweep_v025_nats_sidebar),
    ("v025-nats-messages", "result-grid", "populated", sweep_v025_nats_messages),
    ("v025-nats-keys", "result-grid", "populated", sweep_v025_nats_keys),
    ("v025-nats-subscribe", "result-grid", "populated", sweep_v025_nats_subscribe),
    ("v021-firebird-picker", "new-connection", "sample", |c| sweep_v021_firebird_dialog(c, false, false)),
    ("v021-firebird-form", "new-connection", "sample", |c| sweep_v021_firebird_dialog(c, true, false)),
    ("v021-firebird-form-options", "new-connection", "sample", |c| sweep_v021_firebird_dialog(c, true, true)),
    ("v021-firebird-sidebar", "connection-tree", "sample", |c| sweep_v021_firebird_sidebar(c, false)),
    ("v021-firebird-ddl", "connection-tree", "sample", |c| sweep_v021_firebird_sidebar(c, true)),
    ("v021-firebird-grid", "result-grid", "populated", sweep_v021_firebird_grid),
    ("v021-firebird-explain", "result-grid", "sample", |c| sweep_v021_firebird_explain(c, false)),
    ("v021-firebird-explain-diagram", "result-grid", "sample", |c| sweep_v021_firebird_explain(c, true)),
    ("v021-firebird-processes", "connection-tree", "sample", sweep_v021_firebird_processes),
    ("v021-firebird-dashboard", "connection-tree", "sample", sweep_v021_firebird_dashboard),
    ("v021-firebird-backup", "connection-tree", "sample", |c| sweep_v021_firebird_backup(c, false)),
    ("v021-firebird-restore", "connection-tree", "sample", |c| sweep_v021_firebird_backup(c, true)),
    ("v018b-completion-detail", "connection-tree", "sample", sweep_v018b_completion_detail),
    ("v019-hover-connection", "connection-tree", "sample", |c| sweep_v019_hover_card(c, "connection")),
    ("v019-hover-mongo-collection", "connection-tree", "sample", |c| sweep_v019_hover_card(c, "mongo")),
    ("v019-hover-redis-key", "redis", "sample", |c| sweep_v019_hover_card(c, "redis")),
    ("v019-hover-table-comments", "connection-tree", "sample", |c| sweep_v019_hover_card(c, "table-comments")),
    ("v019-hover-bottom-row", "connection-tree", "sample", |c| sweep_v019_hover_card(c, "bottom-row")),
    ("v019-hover-many-indexes", "connection-tree", "sample", |c| sweep_v019_hover_card(c, "many-indexes")),
    ("v019-run-split-button-sql", "connection-tree", "sample", |c| sweep_v019_run_split(c, true)),
    ("v019-db2-explain", "result-grid", "sample", sweep_db2_explain),
    ("v019-db2-processes", "connection-tree", "sample", sweep_db2_processes),
    ("v019-db2-dashboard", "connection-tree", "sample", sweep_db2_dashboard),
];

/// What a capture seed does in its window before the shot, if anything.
fn sweep_seed_script(name: &str) -> Option<SweepScript> {
    match name {
        "ssh-profile-open" => Some(|c| sweep_ssh_profile_picked(c, true)),
        "ssh-profile-linked" => Some(|c| sweep_ssh_profile_picked(c, false)),
        "v019-run-split-button" => Some(|c| sweep_v019_run_split(c, false)),
        _ => name.starts_with("shell-addon").then_some(sweep_shell_addon as SweepScript),
    }
}

/// The MongoDB Shell add-on is a row under MongoDB in the driver list (the Tools tab lists the free-standing tools
/// only): show the NoSQL drivers so MongoDB and its add-on are in view, with MongoDB's queued update dropped.
fn sweep_shell_addon(c: &mut SweepCapture) -> Result<(), String> {
    c.with_app(|this, _, cx| {
        this.driver_ui.queue.cancel("mongodb");
        this.driver_ui.model.set_filter(driver_manager::DriverFilter::Category(engine_driver_host::DriverCategory::Nosql));
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// Several rows selected by a drag over the cells, then (`menu`) the menu of one of them: the trash button and the menu
/// entry say how many rows they delete.
fn sweep_grid_drag(c: &mut SweepCapture, menu: bool) -> Result<(), String> {
    c.settle();
    let rows = c.with_app(|this, _, _| this.view(this.active_id()).grid_scroll.0.borrow().base_handle.bounds());
    let at = |row: f32, x: f32| rows.origin + gpui::point(px(x), px((row + 0.5) * theme::ROW_HEIGHT));
    let left = gpui::MouseButton::Left;
    let press = |button, position| gpui::MouseDownEvent { position, modifiers: Default::default(), button, click_count: 1, first_mouse: false };
    let events = [
        gpui::PlatformInput::MouseDown(press(left, at(1.0, 120.0))),
        gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent { position: at(5.0, 300.0), pressed_button: Some(left), modifiers: Default::default() }),
        gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { button: left, position: at(5.0, 300.0), modifiers: Default::default(), click_count: 1 }),
        gpui::PlatformInput::MouseDown(press(gpui::MouseButton::Right, at(3.0, 300.0))),
    ];
    for event in events.into_iter().take(if menu { 4 } else { 3 }) {
        c.cx.update_window(c.handle, |_, window, app| {
            window.dispatch_event(event, app);
        })
        .map_err(|error| error.to_string())?;
        c.settle();
    }
    let name = c.name.clone();
    c.shot_all(&name)
}

fn sweep_value_panel(c: &mut SweepCapture, placement: CellDetailPlacement) -> Result<(), String> {
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.select_grid_cell(tab, crate::grid::CellPosition { row: 1, column: 1 });
        this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
        this.set_cell_detail_placement(tab, placement, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// Counts the rows of each referencing table of the sweep's `orders`: one is refused, one is past the cap.
struct SweepRelated;

impl crate::app::find_data::FindSession for SweepRelated {
    fn tables(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn columns(&mut self, _table: &str) -> Result<Option<Vec<engine_driver_api::sql::TableColumn>>, String> {
        Ok(None)
    }

    fn search(&mut self, _table: &str, sql: &str, _control: &crate::app::structure_edit::apply::ApplyControl, _timeout: Duration) -> Result<Vec<Vec<Option<String>>>, crate::app::find_data::SearchFail> {
        if sql.contains("\"audit_log\"") {
            return Err(crate::app::find_data::SearchFail::Failed("permission denied for table audit_log".into()));
        }
        let count = if sql.contains("order_items") { "3" } else if sql.contains("events") { "1001" } else { "1" };
        Ok(vec![vec![Some(count.to_owned())]])
    }
}

/// "Related rows" under the Row tab of `orders`: the referenced row, and counted, capped and refused referencing tables. On a
/// Production connection the lines have no counts and the header has the "Count" button.
fn sweep_related_rows(c: &mut SweepCapture, placement: CellDetailPlacement, production: bool) -> Result<(), String> {
    use engine_driver_api::sql::{TableForeignKey, TableProperties};
    sweep_open_orders(c);
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        // The seeded tree lists the connection's objects without a session: the section needs it connected.
        let connection = this.workspace.tab(tab).expect("the orders tab").connection_id.clone();
        if let Some(epoch) = this.sessions.begin_connect(&connection) {
            this.sessions.finish_connect(&connection, epoch, Ok(()));
        }
        let key = |table: &str, column: &str, referenced_table: &str, referenced_column: &str| TableForeignKey {
            name: format!("{table}_{column}_fk"),
            table: table.into(),
            columns: vec![column.into()],
            referenced_table: referenced_table.into(),
            referenced_columns: vec![referenced_column.into()],
            on_update: None,
            on_delete: None,
            definition: None,
        };
        let references = ["order_items", "payments", "events", "audit_log"].map(|table| key(&format!("public.{table}"), "order_id", "public.orders", "id"));
        let props = TableProperties { foreign_keys: Some(vec![key("public.orders", "name", "public.customers", "name")]), references: Some(references.to_vec()), ..TableProperties::default() };
        let panel = &mut this.workspace.runtime_mut(tab).expect("the orders tab").columns_panel;
        let asked = panel.props.key.clone().expect("the keys were asked for");
        assert!(panel.props.finish(&asked, Ok(props)));
        this.find_data_injected = Some(Arc::new(|_: &crate::app::data_transfer::Namespace| -> Result<Box<dyn crate::app::find_data::FindSession>, String> { Ok(Box::new(SweepRelated)) }));
        if production {
            this.connection_policy.set_profile(&connection, engine_connect::profile::ConnectionProfile { type_id: engine_connect::profile::PRODUCTION.into(), ..Default::default() });
        }
        this.select_grid_cell(tab, crate::grid::CellPosition { row: 2, column: 0 });
        this.open_cell_detail_tab(tab, CellDetailTab::Row, cx);
        this.set_cell_detail_placement(tab, placement, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// The Value panel docked at the bottom, its header held and dragged to `to` (points) without a
/// release: the drop zone under the pointer and the drag ghost.
fn sweep_panel_drag(c: &mut SweepCapture, to: (f32, f32)) -> Result<(), String> {
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.select_grid_cell(tab, crate::grid::CellPosition { row: 1, column: 1 });
        this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
        this.set_cell_detail_placement(tab, CellDetailPlacement::Bottom, cx);
    });
    c.settle();
    let left = Some(gpui::MouseButton::Left);
    let from = gpui::point(gpui::px(725.0), gpui::px(600.0));
    let steps = [from + gpui::point(gpui::px(10.0), gpui::px(0.0)), gpui::point(gpui::px(to.0), gpui::px(to.1)), gpui::point(gpui::px(to.0 + 1.0), gpui::px(to.1))];
    c.cx.update_window(c.handle, |_, window, app| {
        window.dispatch_event(
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { position: from, modifiers: Default::default(), button: gpui::MouseButton::Left, click_count: 1, first_mouse: false }),
            app,
        );
    })
    .map_err(|error| error.to_string())?;
    for position in steps {
        c.cx.update_window(c.handle, |_, window, app| {
            window.dispatch_event(gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent { position, pressed_button: left, modifiers: Default::default() }), app);
        })
        .map_err(|error| error.to_string())?;
        c.settle();
    }
    let name = c.name.clone();
    c.shot_all(&name)
}

/// A date cell offers the convert-preview menu: the value header then holds the label, the menu and
/// the edit/copy buttons, here in the narrowest side panel.
fn sweep_value_panel_convert(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    let found = c.with_app(|this, _, cx| {
        let tab = this.active_id();
        // The resizable layout reads the width when it first renders: set it before opening.
        if let Some(runtime) = this.workspace.active_tab().map(|tab| tab.id).and_then(|id| this.workspace.runtime_mut(id)) {
            runtime.cell_detail.right_width = 240.0;
        }
        this.select_grid_cell(tab, crate::grid::CellPosition { row: 0, column: 0 });
        this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
        this.set_cell_detail_placement(tab, CellDetailPlacement::Right, cx);
        (0..24).any(|column| {
            this.select_grid_cell(tab, crate::grid::CellPosition { row: 0, column });
            this.refresh_cell_detail(tab);
            this.selected_cell_detail(tab)
                .is_some_and(|detail| !crate::cell_value::convert_options(&detail.value).is_empty())
        })
    });
    if !found {
        return Err("no cell with convert options in the first row".into());
    }
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// What the map captures draw: four districts (one with a lake), two rivers and a scatter of points around Hanoi,
/// as PostGIS prints them (hex EWKB, SRID 4326), plus a NULL.
fn sweep_places() -> Vec<Option<String>> {
    let srid = Some(4326);
    let district = |cx: f64, cy: f64, rx: f64, ry: f64, wobble: f64| -> Vec<(f64, f64)> {
        (0..=11)
            .map(|i| {
                let angle = (i % 11) as f64 / 11.0 * std::f64::consts::TAU;
                let r = 1.0 + wobble * ((i % 11) as f64 * 2.3).sin();
                (cx + rx * r * angle.cos(), cy + ry * r * angle.sin())
            })
            .collect()
    };
    let lake: Vec<(f64, f64)> = (0..=7)
        .map(|i| {
            let angle = (i % 7) as f64 / 7.0 * std::f64::consts::TAU;
            (105.835 + 0.012 * angle.cos(), 21.03 + 0.008 * angle.sin())
        })
        .collect();
    let mut values = vec![
        Some(map_polygon_rings_hex(&[district(105.85, 21.03, 0.07, 0.045, 0.18), lake], srid)),
        Some(map_polygon_rings_hex(&[district(105.72, 21.0, 0.05, 0.05, 0.2)], srid)),
        Some(map_polygon_rings_hex(&[district(105.9, 21.12, 0.06, 0.04, 0.15)], srid)),
        Some(map_polygon_rings_hex(&[district(105.97, 20.97, 0.04, 0.05, 0.25)], srid)),
        Some(map_line_hex(&(0..14).map(|i| (105.62 + 0.03 * i as f64, 21.06 + 0.025 * (i as f64 * 0.9).sin())).collect::<Vec<_>>(), srid)),
        Some(map_line_hex(&(0..10).map(|i| (105.78 + 0.02 * (i as f64 * 0.7).cos(), 20.88 + 0.03 * i as f64)).collect::<Vec<_>>(), srid)),
        None,
    ];
    let mut random = MapRandom(7);
    for _ in 0..24 {
        values.push(Some(map_point_hex(105.66 + random.next() * 0.38, 20.9 + random.next() * 0.26, srid)));
    }
    values
}

fn sweep_map_data(c: &mut SweepCapture) {
    sweep_map_values(c, sweep_places());
}

fn sweep_map_values(c: &mut SweepCapture, values: Vec<Option<String>>) {
    c.with_app(|this, _, cx| {
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(map_batch(values, "geometry"))]))));
        this.reset_active_view();
        cx.notify();
    });
    c.settle();
}

/// The value panel on a district with a lake, Map view.
fn sweep_map_value_panel(c: &mut SweepCapture) -> Result<(), String> {
    sweep_map_data(c);
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        let position = crate::grid::CellPosition { row: 0, column: 1 };
        this.select_grid_cell(tab, position);
        this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
        this.set_cell_detail_placement(tab, CellDetailPlacement::Right, cx);
        this.set_binary_mode(tab, position, results::binary_view::BinaryMode::Map, cx);
    });
    c.settle();
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// Thousands of points and polygons: dots are drawn as batched paths past 1 500 of them.
fn sweep_map_dense(c: &mut SweepCapture) -> Result<(), String> {
    sweep_map_values(c, scattered(300, 4_000));
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.toggle_map_presentation(tab, cx);
    });
    c.settle();
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// The whole result on the map; with `hover`, the pointer over the first district.
fn sweep_map_result(c: &mut SweepCapture, hover: bool) -> Result<(), String> {
    sweep_map_data(c);
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.toggle_map_presentation(tab, cx);
    });
    c.settle();
    c.settle();
    if hover {
        let at = c.with_app(|this, _, cx| this.av().map.view_for_test().map(|map| map.read(cx).window_point_for_test(105.87, 21.05)));
        let at = at.ok_or("the map is not shown")?;
        c.cx.update_window(c.handle, |_, window, app| {
            window.dispatch_event(
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent { position: at, pressed_button: None, modifiers: Default::default() }),
                app,
            );
        })
        .map_err(|error| error.to_string())?;
        c.settle();
    }
    let name = c.name.clone();
    c.shot_all(&name)
}

/// The pointer over the inactive Welcome tab (left of the active data tab): its hover fill.
fn sweep_tab_hover(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    let at = gpui::point(gpui::px(300.0), gpui::px(91.0));
    c.cx.update_window(c.handle, |_, window, app| {
        window.dispatch_event(gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent { position: at, pressed_button: None, modifiers: Default::default() }), app);
    })
    .map_err(|error| error.to_string())?;
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

fn sweep_history_place(c: &mut SweepCapture, place: crate::settings::HistoryDetailPlace) -> Result<(), String> {
    c.settle(); // the scenario opens the tab and selects the failed run after 500 ms
    c.with_app(|this, _, cx| this.set_history_place(place, cx));
    c.settle();
    let name = c.name.clone();
    let shot = c.shot_all(&name);
    // The place is a setting: put it back for the captures after this one.
    c.with_app(|this, _, cx| this.set_history_place(crate::settings::HistoryDetailPlace::Right, cx));
    shot
}

/// The Tasks tab with a few tasks of every look (a schedule, one that runs now, one that failed, one that is off), and the Save as Task
/// dialog over it when `dialog` is set (a weekly schedule, so the day buttons show).
fn sweep_tasks(c: &mut SweepCapture, dialog: bool) -> Result<(), String> {
    use engine_storage::tasks as store;
    let db = super::test_data::tasks_db();
    for task in store::list(&db).unwrap_or_default() {
        let _ = store::delete(&db, &task.id);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |elapsed| elapsed.as_secs_f64());
    let (postgres, sqlite) = (crate::ui_fixture::POSTGRES_ID, crate::ui_fixture::SQLITE_ID);
    let record = |id: &str, name: &str, kind: &str, connection: &str, schedule: &str, enabled: bool| store::TaskRecord {
        id: id.into(),
        name: name.into(),
        kind: kind.into(),
        connection_id: connection.into(),
        settings_json: r#"{"v":1,"allow_production":false}"#.into(),
        schedule_json: schedule.into(),
        enabled,
        run_missed: true,
        notify_success: false,
        created_at: now - 86_400.0 * 9.0,
        updated_at: now - 86_400.0 * 9.0,
    };
    let run = |task: &str, ago: f64, outcome: &str, ms: i64, rows: Option<i64>, message: &str, log: &str, output: &str| store::TaskRun {
        id: 0,
        task_id: task.into(),
        started_at: now - ago,
        duration_ms: ms,
        outcome: outcome.into(),
        started_by: if ago.rem_euclid(2.0) < 1.0 { "schedule".into() } else { "manual".into() },
        row_count: rows,
        bytes: rows.map(|rows| rows * 96),
        message: message.into(),
        log: log.into(),
        output_path: output.into(),
    };
    for task in [
        record("t1", "Nightly orders export", "data_transfer", postgres, r#"{"v":1,"kind":"daily","time":"02:00"}"#, true),
        record("t2", "Weekday backup", "backup", postgres, r#"{"v":1,"kind":"weekly","time":"23:30","days":[1,2,3,4,5]}"#, true),
        record("t3", "Clean the staging tables", "run_script", sqlite, r#"{"v":1,"kind":"every","minutes":60}"#, true),
        record("t4", "Schema drift report", "compare_schema", postgres, r#"{"v":1,"kind":"daily","time":"06:00"}"#, false),
        record("t5", "Refresh the reporting copy", "data_transfer", postgres, r#"{"v":1,"kind":"manual"}"#, true),
        {
            // A script written in the dialog, weekly: Edit opens the dialog on it.
            let mut task = record("t6", "Monday report tables", "run_script", sqlite, r#"{"v":1,"kind":"weekly","time":"06:15","days":[1,3,5]}"#, true);
            task.settings_json = format!(r#"{{"v":1,"allow_production":false,"source":"text","sql":"REFRESH MATERIALIZED VIEW weekly_totals;","namespace":{{"connection":"{sqlite}","database":"main","schema":"main"}}}}"#);
            task
        },
    ] {
        store::save(&db, &task).map_err(|error| error.to_string())?;
    }
    let runs = [
        run("t1", 3_600.0 * 9.0, "ok", 41_000, Some(182_340), "3 table(s), 182340 rows", "orders: 120000 rows read, 120000 written\ncustomers: 62340 rows read, 62340 written", "/Users/someone/Downloads/tablex"),
        run("t1", 3_600.0 * 33.0, "ok", 39_500, Some(181_900), "3 table(s), 181900 rows", "orders: 119800 rows read, 119800 written", "/Users/someone/Downloads/tablex"),
        run("t1", 3_600.0 * 57.0, "cancelled", 3_100, Some(2_000), "The run was cancelled.", "", ""),
        run("t2", 3_600.0 * 20.0, "ok", 128_000, None, "Done, 48.2 MB", "pg_dump: dumping contents of table \"public.orders\"", "/Users/someone/Backups/warehouse.dump"),
        run("t3", 1_800.0, "failed", 420, Some(0), "#2 line 3: DELETE FROM stage_events WHERE ts < now() -- no such table: stage_events", "#2 line 3: DELETE FROM stage_events WHERE ts < now() -- no such table: stage_events", ""),
        run("t3", 5_400.0, "ok", 380, Some(512), "2 statements ran, 0 failed", "", ""),
    ];
    for run in runs {
        store::add_run(&db, &run).map_err(|error| error.to_string())?;
    }
    c.with_app(|this, window, cx| {
        this.open_tasks(window, cx);
        this.seed_task_running_for_scenario("t5", "Table 2 of 3, 48120 rows read", cx);
    });
    c.settle();
    let name = c.name.clone();
    if !dialog {
        return c.shot_all(&name);
    }
    c.with_app(|this, window, cx| this.edit_task("t6", window, cx));
    c.settle();
    c.shot_all(&name)
}

/// Named diagrams on the diagram catalog: `tables` (tables of two schemas, one the server does not have), `empty` (nothing in it yet),
/// `selected` (the missing table selected, the inspector open), `menu` (the canvas menu), `list` (the Diagrams
/// dialog), `new` (the name dialog), `taken` (the name dialog refusing a name another diagram has).
fn sweep_named_diagram(c: &mut SweepCapture, stage: &str) -> Result<(), String> {
    use crate::app::results::diagram::model::TableRef;
    let connection = crate::ui_fixture::SQLITE_ID;
    let at = |schema: &str, table: &str| TableRef { database: "main".into(), schema: Some(schema.into()), table: table.into() };
    let stage = stage.to_owned();
    let tables = vec![at("sales", "Invoice"), at("sales", "InvoiceLine"), at("music", "Track"), at("music", "Album"), at("music", "Artist"), at("music", "Gone")];
    c.with_app(|this, window, cx| {
        let home = Some(crate::app::results::diagram::store::Home { database: "main".into(), schema: Some("sales".into()) });
        let id = this.create_named_diagram(connection, "Revenue", home, cx);
        if stage != "empty" {
            this.add_to_named_diagram(&id, &tables, cx);
        }
        if matches!(stage.as_str(), "list" | "new" | "taken") {
            this.create_named_diagram(connection, "Audit trail", None, cx);
            this.create_named_diagram(connection, "Catalog", None, cx);
            if stage == "list" {
                this.open_diagrams_dialog(connection, window, cx);
            } else {
                let target = crate::app::results::diagram::named_dialog::NameFor::New { connection: connection.into(), home: None, tables: Vec::new() };
                this.open_diagram_name_dialog(target, window, cx);
            }
        }
    });
    for _ in 0..8 {
        c.settle();
    }
    match stage.as_str() {
        "selected" => {
            c.with_app(|this, _, cx| {
                let tab = this.workspace.active_tab().map(|tab| tab.id).expect("the diagram tab");
                if let Some(view) = this.diagram_views.get(&tab).cloned() {
                    // The table the server does not have: its inspector says so.
                    view.update(cx, |view, cx| {
                        view.panel = Some(crate::app::results::diagram::view::Panel::Inspector);
                        let gone = view.snapshot.as_ref().and_then(|s| s.graph.entities.iter().position(|e| e.table.table == "Gone"));
                        if let Some(index) = gone {
                            view.selected = Some(crate::app::results::diagram::model::EntityId(index));
                            view.selection = vec![crate::app::results::diagram::model::EntityId(index)];
                        }
                        cx.notify();
                    });
                }
            });
            for _ in 0..8 {
                c.settle();
            }
        }
        "taken" => {
            // The name of another diagram, with another case: the dialog refuses it where it is typed.
            c.key("secondary-a");
            c.type_text("audit trail");
            c.key("enter");
        }
        // A right click on the empty corner of the canvas.
        "menu" => c.mouse(330.0, 150.0, gpui::MouseButton::Right),
        _ => {}
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

fn sweep_error_log(c: &mut SweepCapture, place: crate::settings::ErrorLogPlace) -> Result<(), String> {
    c.with_app(|this, window, cx| {
        this.report_error(Area::Query, None, "relation \"orders_archive\" does not exist");
        this.report_warning(Area::Navigator, None, "Could not refresh the schema list: connection reset by peer");
        this.report_error(Area::Connect, None, "connection refused (os error 61)");
        this.report_error(Area::Export, None, "No space left on device while writing export.csv");
        let mut next = (**this.settings).clone();
        next.appearance.set_error_log(place);
        this.apply_settings(next, None, cx);
        this.open_error_log(None, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    let shot = c.shot_all(&name);
    c.with_app(|this, _, cx| {
        let mut next = (**this.settings).clone();
        next.appearance.set_error_log(crate::settings::ErrorLogPlace::Bottom);
        this.apply_settings(next, None, cx);
    });
    shot
}

/// Cmd+K, then "cai dat" (the Vietnamese UI, where the palette's diacritic-free match is for).
fn sweep_palette_cai_dat(c: &mut SweepCapture) -> Result<(), String> {
    let before = crate::i18n::current();
    crate::i18n::set(crate::i18n::Locale::Vi);
    c.settle();
    // Cmd+K runs this (`OpenCommandPalette`); the typed text then goes to the palette's own input.
    c.with_app(|this, window, cx| this.toggle_command_palette(window, cx));
    c.settle();
    c.type_text("cai dat");
    let name = c.name.clone();
    let shot = c.shot_all(&name);
    crate::i18n::set(before);
    shot
}

/// The Settings page of a setting, highlighted (run at a tall size: the headless window does not scroll to a row).
fn sweep_settings_page(c: &mut SweepCapture, page: super::settings_view::Page) -> Result<(), String> {
    c.settle();
    c.with_app(|this, _, cx| this.settings_go_to_page(page, cx));
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

fn sweep_settings_types(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| this.show_connection_types_for_capture(crate::settings::connection::AgentLevel::Off, window, cx));
    c.settle();
    c.wheel(900.0, 500.0, 6000.0);
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

fn sweep_settings_jump(c: &mut SweepCapture, id: &'static str) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| this.settings_jump_to(id, window, cx));
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The Settings page of a setting, highlighted, found through the search box (the headless window does not
/// scroll to a row, the search puts the row at the top).
fn sweep_settings_search(c: &mut SweepCapture, id: &'static str, search: &str) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| this.settings_jump_to(id, window, cx));
    c.settle();
    c.with_app(|this, window, cx| this.settings_search_for_capture(search, window, cx));
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The Settings page of a setting, highlighted, with its dropdown open.
fn sweep_settings_dropdown(c: &mut SweepCapture, id: &'static str, search: &str) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| this.settings_jump_to(id, window, cx));
    c.settle();
    c.with_app(|this, window, cx| this.settings_search_for_capture(search, window, cx));
    c.settle();
    c.with_app(|this, window, cx| {
        if let Some(page) = this.settings_ui.page.as_ref() {
            page.select_for_test(id).update(cx, |select, cx| select.focus(window, cx));
        }
    });
    c.key("down");
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// Connection Types > Production, with its "Ask before agent changes" dropdown open: Never is disabled.
fn sweep_v019_changes_type(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| this.show_production_type_changes_for_capture(window, cx));
    c.settle();
    // The type editor is at the end of the page: turn the wheel down to it.
    c.wheel(900.0, 500.0, 6000.0);
    c.with_app(|this, window, cx| {
        if let Some(select) = this.type_changes_select_for_capture() {
            select.update(cx, |select, cx| select.focus(window, cx));
        }
    });
    c.key("down");
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The connection dialog's Overrides tab on a Production connection, the level dropdown open (Never disabled) and
/// the "Production databases" input filled.
fn sweep_v019_changes_overrides(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| this.open_scenario_overrides_dialog(window, cx));
    c.settle();
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the dialog did not open")?;
    // Not through `with_app`: the dropdown is opened with a key, and the app must not be mid-update.
    c.cx.update_window(c.handle, |_, window, cx| inputs.show_agent_changes_for_capture(true, window, cx)).expect("the window is open");
    c.settle();
    c.cx.update_window(c.handle, |_, window, cx| inputs.scroll_to_agent_changes_for_capture(window, cx)).expect("the window is open");
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The context menu of a sidebar folder with its "Agent Changes" submenu open.
fn sweep_v019_changes_folder(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        let group = this.create_sidebar_group("Testing", None, cx).expect("a folder");
        let _ = this.set_sidebar_group_agent_changes(&group, Some(engine_connect::profile::ApprovalLevel::Never), cx);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let group = c
        .with_app(|this, _, _| this.navigator.preferences().groups.first().map(|group| group.id.clone()))
        .ok_or("no folder")?;
    c.right_click_row(&NavigatorNodeId::Group { id: group });
    // New subgroup, select connections, rename, move to folder, then Agent Changes.
    for _ in 0..5 {
        c.key("down");
    }
    c.key("right");
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

#[derive(Clone, Copy)]
enum SweepVault {
    /// Settings > Security with the master password on.
    Settings,
    /// The "use a master password" modal, a strong one typed.
    Enable,
    /// The unlock modal.
    Unlock,
    /// The unlock modal after a wrong password.
    UnlockWrong,
}

/// The master password's page and modals, over a store of the sweep's own (temp files, in-memory OS store).
fn sweep_master_password(c: &mut SweepCapture, what: SweepVault) -> Result<(), String> {
    use crate::credentials::CredentialStore as _;
    let kit = VaultKit::new();
    kit.store.write(crate::credentials::SecretKind::Database, "sweep", "secret").map_err(|e| e.to_string())?;
    let store = kit.for_app();
    if !matches!(what, SweepVault::Enable) {
        kit.store.vault_enable(MASTER).map_err(|e| e.to_string())?;
    }
    if matches!(what, SweepVault::Unlock | SweepVault::UnlockWrong) {
        kit.store.vault_lock();
    }
    c.settle();
    c.with_app(|this, window, cx| {
        this.connection_ui.credentials = store;
        match what {
            SweepVault::Settings => this.open_security_settings(window, cx),
            SweepVault::Enable => this.open_password_dialog(super::master_password::PasswordAction::Enable, None, None, window, cx),
            SweepVault::Unlock | SweepVault::UnlockWrong => {
                this.open_password_dialog(super::master_password::PasswordAction::Unlock, None, None, window, cx)
            }
        }
    });
    c.settle();
    match what {
        SweepVault::Enable => c.type_text("Tr0ub4dor&3 horse"),
        SweepVault::UnlockWrong => {
            c.type_text("not-the-password");
            c.key("enter");
            c.settle();
        }
        _ => {}
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The palette on initials: `oi` finds `order_items`, `ci` also `customer_id` of the columns.
fn sweep_palette_initials(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| this.toggle_command_palette(window, cx));
    c.settle();
    c.type_text("oi");
    let name = c.name.clone();
    c.shot_all(&name)
}

fn sweep_sidebar_active_only(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.shot(&format!("{name}-off"), c.handle)?;
    c.with_app(|this, _, cx| {
        let mut options = this.navigator.search_options().clone();
        options.connected_only = true;
        this.update_sidebar_search(options, cx);
    });
    c.settle();
    c.shot(&format!("{name}-on"), c.handle)
}

/// Which menu of the navigator the capture opens.
#[derive(Clone, Copy)]
enum NavigatorMenu {
    /// Two tables selected, right-clicked.
    Bulk,
    /// The same on a MySQL connection (the dialect's own entries).
    BulkMysql,
    /// The Maintenance submenu of a table.
    Maintenance,
    /// One table, right-clicked alone (its whole menu).
    Table,
    /// The connection row, connected.
    Connection,
    /// A column row.
    Column,
    /// A schema row.
    Schema,
}

impl SweepCapture {
    /// The wheel turned by `dy` points (positive scrolls down) over a point of the window.
    fn wheel(&mut self, x: f32, y: f32, dy: f32) {
        self.cx
            .update_window(self.handle, |_, window, app| {
                let position = gpui::point(gpui::px(x), gpui::px(y));
                let delta = gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-dy)));
                window.dispatch_event(
                    gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                        position,
                        delta,
                        modifiers: Default::default(),
                        touch_phase: gpui::TouchPhase::Moved,
                        source: Default::default(),
                    }),
                    app,
                );
            })
            .expect("the window is open");
        self.settle();
    }

    /// A mouse press and release of `button` at a point (in points) of the window.
    fn mouse(&mut self, x: f32, y: f32, button: gpui::MouseButton) {
        self.mouse_with(x, y, button, Default::default());
    }

    /// The same with modifier keys held (shift-click).
    fn mouse_with(&mut self, x: f32, y: f32, button: gpui::MouseButton, modifiers: gpui::Modifiers) {
        self.cx
            .update_window(self.handle, |_, window, app| {
                let position = gpui::point(gpui::px(x), gpui::px(y));
                window.dispatch_event(
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { position, modifiers, button, click_count: 1, first_mouse: false }),
                    app,
                );
                window.dispatch_event(gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { position, modifiers, button, click_count: 1 }), app);
            })
            .unwrap();
        self.settle();
    }

    /// A key (`down`, `escape`) pressed in the window.
    fn key(&mut self, key: &str) {
        let os = self.cx.update(|app| app.platform_info().os);
        let keystroke = gpui::Keystroke::parse_with_os(key, os).expect("a keystroke");
        self.cx.update_window(self.handle, |_, window, app| window.dispatch_keystroke(keystroke, app)).unwrap();
        self.settle();
    }
}

/// The y of the row `id` in the tree, in points: the rows are a fixed height from the top of the list.
fn sweep_row_y(c: &mut SweepCapture, id: &NavigatorNodeId) -> f32 {
    let index = c.with_app(|this, _, _| this.navigator.visible_index(id)).expect("a visible row");
    SWEEP_TREE_TOP + SWEEP_ROW_HEIGHT * (index as f32 + 0.5) - SWEEP_TREE_SCROLL * SWEEP_ROW_HEIGHT
}

const SWEEP_TREE_TOP: f32 = 143.0;
const SWEEP_ROW_HEIGHT: f32 = 28.0;
const SWEEP_TREE_SCROLL: f32 = 0.0;
const SWEEP_TREE_X: f32 = 140.0;

fn sweep_navigator_menu(c: &mut SweepCapture, menu: NavigatorMenu) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    let pg = crate::ui_fixture::POSTGRES_ID;
    let table = |name: &str| NavigatorNodeId::Object { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: name.into() };
    let (orders, customers) = (table("orders"), table("fixture_table_01"));
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        // The Mongo sample tree would fill the screenful: close it.
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        if matches!(menu, NavigatorMenu::BulkMysql) {
            this.saved_connections.iter_mut().find(|saved| saved.matches_id(pg)).expect("the fixture connection").kind = ConnectionKind::Mysql;
        }
        match menu {
            NavigatorMenu::Bulk | NavigatorMenu::BulkMysql | NavigatorMenu::Maintenance => {
                this.navigator.select_visible(&orders, false, false);
                this.navigator.select_visible(&customers, true, false);
            }
            NavigatorMenu::Table | NavigatorMenu::Connection | NavigatorMenu::Column | NavigatorMenu::Schema => {}
        }
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let target = match menu {
        NavigatorMenu::Column => {
            let folder = NavigatorNodeId::TableFolder { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into(), folder: crate::navigator::TableFolder::Columns };
            c.with_app(|this, _, cx| {
                this.apply_scenario_expansion(&table("orders"));
                this.apply_scenario_expansion(&folder);
                cx.notify();
            });
            c.settle();
            NavigatorNodeId::Column { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into(), column: "id".into() }
        }
        NavigatorMenu::Schema => NavigatorNodeId::Schema { connection: pg.into(), database: "warehouse".into(), schema: "public".into() },
        NavigatorMenu::Connection => NavigatorNodeId::Connection { connection: pg.into() },
        _ => orders.clone(),
    };
    if std::env::var("TABLEX_SWEEP_PROBE").is_ok() {
        return c.shot(&format!("{name}-probe"), c.handle);
    }
    let y = sweep_row_y(c, &target);
    c.mouse(SWEEP_TREE_X, y, gpui::MouseButton::Right);
    if matches!(menu, NavigatorMenu::Maintenance) {
        // Arrow down to the Maintenance entry: selecting a submenu opens it.
        let downs = std::env::var("TABLEX_SWEEP_DOWNS").ok().and_then(|value| value.parse().ok()).unwrap_or(15);
        for _ in 0..downs {
            c.key("down");
        }
    }
    c.shot(&name, c.handle)
}

/// The tree of an Oracle connection (its groups, no Postgres ones) and the menu of one of its tables (Generate SQL, New, Maintenance).
fn sweep_oracle_navigator(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    let pg = crate::ui_fixture::POSTGRES_ID;
    let orders = NavigatorNodeId::Object { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() };
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        // The fixture connection is an Oracle one before its tree is seeded: the groups of the schema are the dialect's.
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(pg)).expect("the fixture connection").kind = ConnectionKind::Oracle;
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    c.shot(&format!("{name}-tree"), c.handle)?;
    let y = sweep_row_y(c, &orders);
    c.mouse(SWEEP_TREE_X, y, gpui::MouseButton::Right);
    c.shot(&format!("{name}-table-menu"), c.handle)
}

/// The Plan view of an Oracle `EXPLAIN PLAN` (the rows of `PLAN_TABLE` captured from a real server), a node selected.
fn sweep_oracle_explain(c: &mut SweepCapture) -> Result<(), String> {
    sweep_explain_plan(c, crate::connections::ConnectionKind::Oracle, engine_plan::ExplainDialect::Oracle, "oracle/join_estimate.tsv", 7)
}

/// The Plan view of a Db2 `EXPLAIN PLAN` (the rows read from its explain tables, captured from a real server), a node selected.
fn sweep_db2_explain(c: &mut SweepCapture) -> Result<(), String> {
    sweep_explain_plan(c, crate::connections::ConnectionKind::Db2, engine_plan::ExplainDialect::Db2, "db2/join_estimate.tsv", 8)
}

/// A plan of `fixture` shown in the Plan view of a tab on a connection of `kind`, with node `selected` selected.
fn sweep_explain_plan(
    c: &mut SweepCapture,
    kind: crate::connections::ConnectionKind,
    dialect: engine_plan::ExplainDialect,
    fixture: &str,
    selected: usize,
) -> Result<(), String> {
    let plan = crate::plan_view::fixtures::plan(dialect, engine_plan::ExplainMode::Estimate, fixture);
    sweep_show_plan(c, kind, dialect, engine_plan::ExplainMode::Estimate, plan, selected)
}

/// `plan` shown in the Plan view of a tab on a connection of `kind`, with node `selected` selected.
fn sweep_show_plan(
    c: &mut SweepCapture,
    kind: crate::connections::ConnectionKind,
    dialect: engine_plan::ExplainDialect,
    mode: engine_plan::ExplainMode,
    plan: engine_plan::Plan,
    selected: usize,
) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        let key = uuid::Uuid::new_v4();
        this.saved_connections.push(SavedConnection {
            id: key,
            name: dialect.name().into(),
            uri: "unused://nowhere".into(),
            kind,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        });
        let key = key.to_string();
        let epoch = this.sessions.begin_connect(&key).unwrap();
        this.sessions.finish_connect(&key, epoch, Ok(()));
        let sql = "SELECT c.name, COUNT(*) AS n, SUM(o.total) AS total FROM customers c JOIN orders o ON o.customer_id = c.id WHERE c.id < 300 AND o.total > 100 GROUP BY c.name ORDER BY total DESC";
        let tab = this.workspace.open_query_tab_with_metadata("orders report", TabMetadata { connection_id: key.clone(), ..Default::default() });
        this.workspace.tab_mut(tab).unwrap().sql = sql.into();
        this.workspace.activate_tab(tab);
        let run = this.workspace.runtime_mut(tab).unwrap().query.begin().unwrap();
        this.query_tasks.registry.register(tab, run);
        let explain = ExplainRun { dialect, mode, read_only: false };
        let request = SqlRun {
            tab_id: tab,
            kind: RunKind::Explain(explain),
            connection: key,
            sql: sql.into(),
            database: String::new(),
            collection: String::new(),
            limit: drivers::EXPLAIN_ROW_LIMIT,
            offset: 0,
            confirmed: false,
            read_only: false,
        };
        this.finish_explain_run(run, request, explain, Ok(plan), cx);
        this.select_plan_node(tab, selected, cx);
        cx.notify();
    });
    c.settle();
    c.shot(&name, c.handle)
}

/// The review of dropping two tables selected together.
fn sweep_bulk_drop_review(c: &mut SweepCapture) -> Result<(), String> {
    let pg = crate::ui_fixture::POSTGRES_ID;
    let table = |name: &str| NavigatorNodeId::Object { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: name.into() };
    let (orders, customers) = (table("orders"), table("fixture_table_01"));
    c.with_app(|this, window, cx| {
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        this.navigator.select_visible(&orders, false, false);
        this.navigator.select_visible(&customers, true, false);
        this.navigator_ui.generation = this.navigator.generation();
        this.run_object_menu_item(crate::app::object_actions::ObjectMenuItem::Drop(crate::app::object_actions::ObjectKind::Table), &orders, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// The URL box of the connection dialog: empty, then a URL with a password typed into it (the fields fill, the password
/// becomes the mask), then with the eye open.
fn sweep_connection_url(c: &mut SweepCapture) -> Result<(), String> {
    let inputs = c
        .with_app(|this, _, _| this.connection_ui.last_inputs.clone())
        .ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| {
        let kind = crate::connections::ConnectionKind::Postgres;
        inputs.kind.set(kind);
        inputs.apply_kind_placeholders(kind, window, cx);
        inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&format!("{name}-empty"))?;
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("postgresql://alice:s3cret@db.example.com/shop");
    c.shot_all(&format!("{name}-masked"))?;
    c.with_app(|_, window, cx| inputs.toggle_url_reveal(window, cx));
    c.settle();
    c.shot_all(&format!("{name}-revealed"))
}

/// The type picker with the presets in it (Relational, Docs/Cache/Search, Analytics and Time series, each with a preset chosen),
/// then the form of a preset.
/// The picker and the form when a driver is only in the catalog (the Driver Manager fixture's
/// MySQL, made not installed): its tile and the presets over it carry the not-installed mark, and
/// the form says when the driver is installed.
fn sweep_connection_driver_missing(c: &mut SweepCapture) -> Result<(), String> {
    use super::super::driver_manager::RowStatus;
    use crate::connection_dialog::ConnectionDialogStep;
    use engine_driver_host::DriverCatalogState;
    c.with_app(|this, window, cx| {
        let ui = &mut this.driver_ui;
        if let Some(item) = ui.catalog.iter_mut().find(|item| item.id == "mysql") {
            item.state = DriverCatalogState::Available;
        }
        ui.records.remove("mysql");
        ui.model.rebuild(&ui.catalog, &ui.records, &crate::drivers::current_target());
        // Read as a real catalog and store would be, so the picker knows which drivers exist.
        ui.installed = ui
            .model
            .rows()
            .iter()
            .filter(|row| matches!(row.status, RowStatus::Installed | RowStatus::UpdateAvailable))
            .map(|row| row.id.clone())
            .collect();
        ui.snapshot_applied = true;
        ui.catalog_fresh = true;
        this.open_connection_dialog(None, window, cx);
    });
    c.settle();
    let inputs = c
        .with_app(|this, _, _| this.connection_ui.last_inputs.clone())
        .ok_or("the connection dialog is not open")?;
    let name = c.name.clone();
    c.with_app(|_, window, cx| {
        inputs.pick_tile("tidb", window, cx);
        inputs.set_step(ConnectionDialogStep::Picker, window, cx);
    });
    c.settle();
    c.shot_all(&format!("{name}-picker"))?;
    // The list view: the mark sits at the end of the row.
    c.mouse(303.0, 146.0, gpui::MouseButton::Left);
    c.shot_all(&format!("{name}-picker-list"))?;
    c.mouse(274.0, 146.0, gpui::MouseButton::Left);
    // The "driver is not installed" dialog is held back while a scenario runs; let it open here,
    // the way it does in the app, for the two Next shots.
    let handle = c.handle;
    let service = c.with_app(|this, _, _| {
        this.driver_ui.installed_loaded = true;
        this.driver_ui.catalog_policy = Some(this.driver_ui.policy);
        this.driver_runtime.window.get_or_insert(handle);
        this.scenario_ui.service.take()
    });
    // Next on a preset (TiDB): the dialog names the driver and says the preset uses it.
    c.mouse(1065.0, 776.0, gpui::MouseButton::Left);
    c.shot_all(&format!("{name}-next-preset"))?;
    // Its Cancel button.
    c.mouse(821.0, 263.0, gpui::MouseButton::Left);
    // Next on the driver's own tile (MySQL): no preset line.
    c.with_app(|_, window, cx| {
        inputs.pick_tile("mysql", window, cx);
        inputs.set_step(ConnectionDialogStep::Picker, window, cx);
    });
    c.settle();
    c.mouse(1065.0, 776.0, gpui::MouseButton::Left);
    c.shot_all(&format!("{name}-next-driver"))?;
    // Its Cancel button (one line shorter: no preset line).
    c.mouse(821.0, 241.0, gpui::MouseButton::Left);
    c.with_app(|this, _, _| this.scenario_ui.service = service);
    c.settle();
    c.with_app(|_, window, cx| {
        inputs.pick_tile("tidb", window, cx);
        inputs.set_step(ConnectionDialogStep::Config, window, cx);
    });
    c.settle();
    c.shot_all(&format!("{name}-form"))
}

/// The Sponsor links: the Welcome page's links, the About dialog and the Settings About page.
fn sweep_sponsor_links(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        let welcome = this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::Welcome).map(|tab| tab.id);
        let welcome = welcome.unwrap_or_else(|| this.workspace.open_welcome_tab());
        this.workspace.activate_tab(welcome);
        cx.notify();
    });
    c.settle();
    c.shot_all(&format!("{name}-welcome"))?;
    c.with_app(|this, window, cx| this.open_about(window, cx));
    c.settle();
    c.shot_all(&format!("{name}-about"))?;
    c.key("escape");
    c.settle();
    c.with_app(|this, window, cx| {
        this.open_settings(window, cx);
        this.settings_go_to_page(super::super::settings_view::Page::About, cx);
    });
    c.settle();
    c.shot_all(&format!("{name}-settings-about"))
}

fn sweep_connection_presets(c: &mut SweepCapture) -> Result<(), String> {
    let inputs = c
        .with_app(|this, _, _| this.connection_ui.last_inputs.clone())
        .ok_or("the connection dialog is not open")?;
    let name = c.name.clone();
    c.with_app(|_, window, cx| inputs.pick_tile("tidb", window, cx));
    c.settle();
    c.shot_all(&format!("{name}-relational"))?;
    c.with_app(|_, window, cx| inputs.pick_tile("valkey", window, cx));
    c.settle();
    c.shot_all(&format!("{name}-docs"))?;
    c.with_app(|_, window, cx| inputs.pick_tile("starrocks", window, cx));
    c.settle();
    c.shot_all(&format!("{name}-analytics"))?;
    c.with_app(|_, window, cx| inputs.pick_tile("questdb", window, cx));
    c.settle();
    c.shot_all(&format!("{name}-time-series"))?;
    // The presets over existing drivers that turn features off: their tile in its own category, then the form with the note that says why.
    for (id, tag) in [
        ("oceanbase", "oceanbase"),
        ("databend", "databend"),
        ("pglite", "pglite"),
        ("polardbmysql", "polardbmysql"),
        ("polardbpostgres", "polardbpostgres"),
        ("opengauss", "opengauss"),
    ] {
        c.with_app(|_, window, cx| {
            inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Picker, window, cx);
            inputs.pick_tile(id, window, cx);
        });
        c.settle();
        c.shot_all(&format!("{name}-{tag}"))?;
        c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
        c.settle();
        c.shot_all(&format!("{name}-{tag}-form"))?;
    }
    c.with_app(|_, window, cx| {
        inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Picker, window, cx);
        inputs.pick_tile("cockroachdb", window, cx);
        inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx);
    });
    c.settle();
    c.shot_all(&format!("{name}-form"))
}

/// Duplicate Table on `orders`: the name dialog, then (Enter) the review it leads to.
fn sweep_duplicate_dialog(c: &mut SweepCapture) -> Result<(), String> {
    let pg = crate::ui_fixture::POSTGRES_ID;
    let orders = NavigatorNodeId::Object { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() };
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        if let Some(origin) = this.object_origin(&orders) {
            this.open_duplicate_table(origin, cx);
        }
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)?;
    c.key("enter");
    c.shot_all(&format!("{name}-review"))
}

/// A collection of the Mongo fixture opened to its Indexes folder, and the menu of one index.
/// The menu of a MongoDB collection row.
fn sweep_mongo_collection_menu(c: &mut SweepCapture) -> Result<(), String> {
    let mongo = crate::ui_fixture::MONGO_ID;
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        let epoch = this.sessions.begin_connect(mongo).expect("not connected yet");
        this.sessions.finish_connect(mongo, epoch, Ok(()));
        this.refresh_mongo_database_node(mongo, "fixture_db_0", cx);
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::POSTGRES_ID.into() });
    });
    c.settle();
    let collection = c
        .with_app(|this, _, _| this.navigator.visible_rows().into_iter().find(|row| row.label == "fixture_collection_00").map(|row| row.id))
        .ok_or("the collection row is not listed")?;
    let y = sweep_row_y(c, &collection);
    c.mouse(SWEEP_TREE_X, y, gpui::MouseButton::Right);
    c.shot(&name, c.handle)
}

fn sweep_mongo_indexes(c: &mut SweepCapture) -> Result<(), String> {
    let mongo = crate::ui_fixture::MONGO_ID;
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        // The seeded tree was made before the connection was up: list the database again, as Refresh does.
        let epoch = this.sessions.begin_connect(mongo).expect("not connected yet");
        this.sessions.finish_connect(mongo, epoch, Ok(()));
        this.refresh_mongo_database_node(mongo, "fixture_db_0", cx);
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::POSTGRES_ID.into() });
    });
    c.settle();
    for label in ["fixture_collection_00", "Indexes"] {
        c.with_app(|this, _, cx| {
            let row = this.navigator.visible_rows().into_iter().find(|row| row.label == label).expect("the row is listed");
            this.handle_navigator_disclosure(&row, cx);
        });
        c.settle();
    }
    c.shot(&name, c.handle)?;
    let index = {
        use crate::navigator::provider_child_id;
        let database = provider_child_id(&NavigatorNodeId::Connection { connection: mongo.into() }, "database:fixture_db_0");
        let collection = provider_child_id(&database, "database:fixture_db_0:collection:fixture_collection_00");
        let folder = provider_child_id(&collection, &super::mongo_index_tree::folder_id("fixture_db_0", "fixture_collection_00"));
        provider_child_id(&folder, &super::mongo_index_tree::item_id("fixture_db_0", "fixture_collection_00", "created_at_1"))
    };
    let y = sweep_row_y(c, &index);
    c.mouse(SWEEP_TREE_X, y, gpui::MouseButton::Right);
    c.shot(&format!("{name}-menu"), c.handle)
}

/// The Extensions folder of the PostgreSQL schema, opened.
fn sweep_pg_extensions(c: &mut SweepCapture) -> Result<(), String> {
    let pg = crate::ui_fixture::POSTGRES_ID;
    let group = |group| NavigatorNodeId::ObjectGroup { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), group };
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        // The 20 sample tables would push the folder off the screen.
        this.navigator.toggle_expansion(&group(ObjectGroup::Tables));
        this.apply_scenario_expansion(&group(ObjectGroup::Extensions));
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// Two tables of one connection dropped on another: the Data Transfer opens with them and that target.
fn sweep_transfer_drop(c: &mut SweepCapture) -> Result<(), String> {
    let pg = crate::ui_fixture::POSTGRES_ID;
    let table = |name: &str| NavigatorNodeId::Object { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: name.into() };
    let ids = [table("orders"), table("fixture_table_01")];
    let target = NavigatorNodeId::Connection { connection: crate::ui_fixture::SQLITE_ID.into() };
    c.with_app(|this, window, cx| {
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        this.drop_tables_on_row(&ids, &target, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)?;
    // Next: the Target step has the connection they were dropped on.
    let view = c.with_app(|this, _, _| this.transfers.values().next().cloned().expect("a transfer tab"));
    c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.next(window, cx))).map_err(|error| error.to_string())?;
    c.settle();
    c.shot_all(&format!("{name}-target"))
}

/// The Data Transfer's file step with one of the new formats chosen (Parquet shows its compression select).
fn sweep_export_format(c: &mut SweepCapture, format: crate::app::data_transfer::sink::FileFormat) -> Result<(), String> {
    let pg = crate::ui_fixture::POSTGRES_ID;
    let ids = [NavigatorNodeId::Object { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() }];
    let target = NavigatorNodeId::Connection { connection: crate::ui_fixture::SQLITE_ID.into() };
    c.with_app(|this, window, cx| {
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        this.drop_tables_on_row(&ids, &target, window, cx);
    });
    c.settle();
    let view = c.with_app(|this, _, _| this.transfers.values().next().cloned().expect("a transfer tab"));
    c.cx.update_window(c.handle, |_, window, app| {
        view.update(app, |view, cx| {
            view.next(window, cx);
            view.set_files_for_test("exports", format, window, cx);
        })
    })
    .map_err(|error| error.to_string())?;
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// Letters typed in the focused tree: the selection follows the prefix ("fix" lands on the first `fixture_table_*`).
fn sweep_type_ahead(c: &mut SweepCapture) -> Result<(), String> {
    c.with_app(|this, window, cx| {
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        this.navigator_ui.generation = this.navigator.generation();
        window.focus(&this.sidebar.focus, cx);
    });
    c.settle();
    for letter in ["f", "i", "x"] {
        c.key(letter);
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// Rename Schema… (the name dialog) or Drop Schema… (its review) on the `public` schema.
fn sweep_schema_dialog(c: &mut SweepCapture, drop: bool) -> Result<(), String> {
    use crate::sql_ddl::NamespaceKind;
    let schema = NavigatorNodeId::Schema { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into() };
    c.with_app(|this, window, cx| {
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        this.navigator.select_visible(&schema, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        let item = if drop {
            crate::app::object_actions::ObjectMenuItem::DropNamespace(NamespaceKind::Schema)
        } else {
            crate::app::object_actions::ObjectMenuItem::RenameNamespace(NamespaceKind::Schema)
        };
        this.run_object_menu_item(item, &schema, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// A replica set nobody answers for: the title, the hosts, the buttons, and the driver's text folded or not. The
/// lightning of the sidebar search is on.
fn sweep_v028_query_error(c: &mut SweepCapture, details: bool) -> Result<(), String> {
    let name = c.name.clone();
    const ERROR: &str = "driver rejected the request: query.failed: Kind: Server selection timeout: No available servers. Topology: { Type: ReplicaSetNoPrimary, Set Name: rs0, Max Set Version: 2, Servers: [ { Address: db1.example.com:27017, Type: Unknown, Error: Kind: I/O error: timed out, labels: {}, source: None, server response: None }, { Address: db2.example.com:27017, Type: Unknown, Error: Kind: I/O error: timed out, labels: {}, source: None, server response: None } ] }, labels: {}, source: None, server response: None";
    c.with_app(|this, _, cx| {
        let tab = this.workspace.active_tab().unwrap().id;
        let run = this.workspace.runtime_mut(tab).unwrap().query.begin().unwrap();
        this.apply_query_result(tab, run, Err(ERROR.into()));
        this.view_mut(tab).grid_ui.error_details = details;
        this.set_sidebar_local_search(true, cx);
        cx.notify();
    });
    c.settle();
    c.shot(&name, c.handle)
}

/// Two stages, each with a view of its own.
fn sweep_v028_stage_views(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    sweep_v021_stage_output(c, 1900.0, "table", "auto")?;
    c.with_app(|this, _, cx| {
        let tab = this.workspace.active_tab().unwrap().id;
        let first = this.aggregate_draft(tab).and_then(|draft| draft.stages.first().map(|stage| stage.id)).unwrap();
        this.set_stage_view(tab, first, crate::app::aggregate::view::AggregateResultView::Json, cx);
    });
    c.settle();
    c.shot(&format!("{name}-mixed"), c.handle)
}

fn sweep_sidebar_link_editor(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, _, cx| this.set_link_with_editor(true, cx));
    c.settle();
    c.shot(&format!("{name}-on"), c.handle)
}

/// The sidebar at its least width and around the width where the buttons of the search row go to a second line.
fn sweep_sidebar_narrow(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    for width in [180.0, 220.0, 250.0] {
        // By the divider: the split keeps the width it was dragged to.
        let from = gpui::point(px(c.with_app(|this, _, _| this.shell.sidebar_width)), px(400.0));
        let to = gpui::point(px(width), from.y);
        let left = gpui::MouseButton::Left;
        let moved = |position| gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent { position, pressed_button: Some(left), modifiers: Default::default() });
        for event in [
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { position: from, modifiers: Default::default(), button: left, click_count: 1, first_mouse: false }),
            moved(gpui::point((from.x + to.x) / 2.0, from.y)),
            moved(to),
            moved(to),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { button: left, position: to, modifiers: Default::default(), click_count: 1 }),
        ] {
            c.cx.update_window(c.handle, |_, window, app| {
                window.dispatch_event(event, app);
            })
            .map_err(|error| error.to_string())?;
            c.settle();
        }
        c.shot(&format!("{name}-{width}"), c.handle)?;
    }
    Ok(())
}

/// The table scrolled sideways: at rest, a part of the way across a column, in the middle and at the far
/// right. The header cells must sit over their body cells and the row-number header over the row numbers.
fn sweep_grid_hscroll(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    for (tag, share) in [("left", 0.0), ("partial", 0.07), ("middle", 0.5), ("right", 1.0)] {
        c.with_app(|this, _, cx| {
            let scroll = this.av().grid_horizontal_scroll.clone();
            let x = (f32::from(scroll.max_offset().x) * share).round();
            scroll.set_offset(gpui::point(gpui::px(-x), scroll.offset().y));
            cx.notify();
        });
        c.settle();
        c.shot(&format!("{name}-{tag}"), c.handle)?;
    }
    Ok(())
}

/// The NULL share in the header: none, `<1%`, a middling one, `99%`, `100%`, a narrow column, a long type and a pinned one.
fn sweep_null_share(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.with_app(|this, _, cx| {
        use arrow_array::{ArrayRef, StringArray};
        const ROWS: usize = 200;
        let column = |name: &str, nulls: usize| {
            let values = (0..ROWS).map(|row| (row >= nulls).then_some("value")).collect::<Vec<_>>();
            (name.to_string(), Arc::new(StringArray::from(values)) as ArrayRef, true)
        };
        let batch = arrow_array::RecordBatch::try_from_iter_with_nullable([
            column("pinned", 24),
            column("filled", 0),
            column("rare", 1),
            column("sparse", 24),
            column("almost_all", 199),
            column("all", ROWS),
            column("narrow", 24),
            column("very_narrow", 24),
        ])
        .expect("batch");
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(batch)]))));
        let tab = this.active_id();
        this.pin_column(tab, 0, cx);
        let layout = &mut this.av_mut().grid_ui.layout;
        for (column, width) in [110.0, 110.0, 110.0, 110.0, 110.0, 110.0, 92.0, 60.0].into_iter().enumerate() {
            layout.set_width(column, width);
        }
        cx.notify();
    });
    c.settle();
    c.shot(&name, c.handle)
}

/// A pinned column and the grid scrolled so the next column sits partly under the sticky row-number and pinned block, as is
/// and after the window got wider: the header cells stay over their body cells and the hidden part starts at the block's edge.
fn sweep_grid_pinned_resize(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.pin_column(tab, 0, cx);
        let layout = &mut this.av_mut().grid_ui.layout;
        for column in 0..layout.widths.len() {
            layout.set_width(column, [96.0, 160.0, 224.0, 128.0, 288.0][column % 5]);
        }
        cx.notify();
    });
    c.settle();
    let scrolled = c.with_app(|this, _, cx| {
        let scroll = this.av().grid_horizontal_scroll.clone();
        scroll.set_offset(gpui::point(gpui::px(-70.0), scroll.offset().y));
        cx.notify();
        f32::from(scroll.max_offset().x) > 70.0
    });
    if !scrolled {
        return Err("the grid does not scroll sideways".into());
    }
    c.settle();
    c.shot(&format!("{name}-as-is"), c.handle)?;
    let size = c.with_app(|_, window, _| window.viewport_size());
    c.cx
        .update_window(c.handle, |_, window, app| {
            window.resize(gpui::size(size.width * 1.2, size.height));
            window.bounds_changed(app);
        })
        .map_err(|error| error.to_string())?;
    c.settle();
    c.shot(&format!("{name}-wider"), c.handle)
}

/// Right-clicks the cell at the first of `ys` (points; the grid's first row sits lower under a SQL editor and moves with the
/// window height) that hits one, `TABLEX_SWEEP_CELL_X` (default 520) across.
fn sweep_right_click_cell(c: &mut SweepCapture, ys: &[f32]) -> Result<(), String> {
    let name = c.name.clone();
    let x = std::env::var("TABLEX_SWEEP_CELL_X").ok().and_then(|value| value.parse().ok()).unwrap_or(520.0);
    for y in ys {
        c.mouse(x, *y, gpui::MouseButton::Right);
        if c.with_app(|this, _, _| this.av().grid_ui.context_cell.is_some()) {
            return Ok(());
        }
        c.key("escape");
    }
    c.shot(&format!("{name}-miss"), c.handle)?;
    Err("the right-click did not land on a cell (the -miss shot shows the window)".into())
}

/// The cell menu alone, from a cell near the top of the grid or near its bottom.
fn sweep_cell_menu(c: &mut SweepCapture, bottom: bool) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    let mut ys = [200.0, 260.0, 330.0, 380.0, 420.0, 470.0, 500.0, 530.0];
    if bottom {
        ys.reverse();
    }
    sweep_right_click_cell(c, &ys)?;
    c.shot(&name, c.handle)
}

/// The cell menu with the first rows of the page selected whole, after pressing `steps` (key, times) in it.
fn sweep_rows_menu(c: &mut SweepCapture, steps: &[(&str, usize)]) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.with_app(|this, _, cx| {
        let tab_id = this.active_id();
        for column in &mut this.workspace.runtime_mut(tab_id).unwrap().structure_columns {
            column.is_generated = Some(false);
            column.auto_increment = Some(column.primary_key);
        }
        let last = crate::grid::CellPosition { row: this.grid(tab_id).row_count().min(13) - 1, column: this.display_column_count(tab_id) - 1 };
        let mut selection = this.view(tab_id).grid_ui.selection.borrow_mut();
        selection.select(crate::grid::CellPosition { row: 0, column: 0 });
        selection.extend_to(last);
        drop(selection);
        cx.notify();
    });
    c.settle();
    // The first point hits a row of both fixtures: the SQL grid starts under an editor, and a click on its header selects the column.
    sweep_right_click_cell(c, &[430.0])?;
    for (key, times) in steps {
        for _ in 0..*times {
            c.key(key);
        }
    }
    c.shot(&name, c.handle)
}

/// The cell menu with its Copy submenu open: right-click a cell, walk down to Copy, go into it, then press `steps` (key, times).
/// The cell is at `TABLEX_SWEEP_CELL_X` (default 520 points) and the first y that hits one.
fn sweep_copy_menu(c: &mut SweepCapture, steps: &[(&str, usize)]) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    sweep_right_click_cell(c, &[200.0, 260.0, 330.0, 380.0, 420.0, 470.0])?;
    // The walk of the copy menu tests: database sort (2), page sort (3), details (3), Pin Column, then Copy.
    let downs = c.with_app(|this, _, _| {
        let tab_id = this.active_id();
        let database_sort = this.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_find()) || this.sql_table_sortable(tab_id);
        2 * usize::from(database_sort) + 3 + 3 + usize::from(this.pinning_available(tab_id) && !this.pinning_locked(tab_id)) + 1
    });
    for _ in 0..downs {
        c.key("down");
    }
    c.key("right");
    // A submenu that does not fit on the right of its menu opens on the left, where the arrow keys cannot go into it (Left
    // goes back to the parent menu): there the shot shows it open, with no entry selected.
    let narrow = c.with_app(|_, window, _| f32::from(window.viewport_size().width) < 1200.0);
    for (key, times) in steps {
        if narrow && *key == "right" {
            break;
        }
        for _ in 0..*times {
            c.key(key);
        }
    }
    c.shot(&name, c.handle)
}

/// What `sweep_clone_row` shows.
#[derive(Clone, Copy, PartialEq)]
enum CloneSweep {
    /// The staged copy under the row it was made from.
    Staged,
    /// The same page after Apply: the copy stays where it was, as an ordinary row with the id the server gave it.
    Applied,
    /// The empty row the footer's + stages under the current row.
    Added,
    /// The cell menu of a driver that does not say which columns are generated, with the reason under the disabled entry.
    Blocked,
}

/// Clone as New Row on the third row: the staged insert right under it (`Staged`), the page once Apply has stored it and
/// read its key back (`Applied`; the fixture has no driver, so the read-back is the cloned row with a new id), the row the
/// footer's + adds (`Added`), or the cell menu of a driver that does not say which columns are generated (`Blocked`).
fn sweep_clone_row(c: &mut SweepCapture, mode: CloneSweep) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.with_app(|this, _, _| {
        let tab_id = this.active_id();
        for column in &mut this.workspace.runtime_mut(tab_id).unwrap().structure_columns {
            column.is_generated = Some(false);
            column.auto_increment = (mode != CloneSweep::Blocked).then_some(column.primary_key);
        }
    });
    if mode == CloneSweep::Blocked {
        sweep_right_click_cell(c, &[200.0, 260.0, 330.0, 380.0, 420.0, 470.0])?;
        return c.shot(&name, c.handle);
    }
    c.with_app(|this, window, cx| {
        let tab_id = this.active_id();
        if mode == CloneSweep::Added {
            this.select_grid_cell(tab_id, crate::grid::CellPosition { row: 2, column: 1 });
            this.stage_empty_sql_insert(tab_id, cx);
        } else {
            this.clone_context_sql_row(tab_id, 2, window, cx);
        }
    });
    c.settle();
    if mode == CloneSweep::Applied {
        sweep_finish_apply(c)?;
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// Finishes the staged clone the way Apply does once the driver answered: the key the server gave the row, the row read back.
fn sweep_finish_apply(c: &mut SweepCapture) -> Result<(), String> {
    use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
    let outcome = c.with_app(|this, _, cx| -> Result<(), String> {
        let tab_id = this.active_id();
        let runtime = this.workspace.runtime(tab_id).ok_or("no tab")?;
        let rows = runtime.pending_sql_rows.clone();
        let key = runtime.structure_columns.iter().find(|column| column.primary_key).ok_or("the fixture has no key")?.name.clone();
        let reported = serde_json::json!({ key.clone(): "9001" }).as_object().cloned().ok_or("no key")?;
        let plan = crate::app::results::apply_in_place::plan_in_place(&runtime.grid, &runtime.structure_columns, &[], &rows, &[reported])
            .ok_or("the fixture's page cannot be read back")?;
        // The read-back: the row the clone was made from, with the new key.
        let crate::grid_source::GridContentSource::Arrow(source) = runtime.grid.source() else {
            return Err("the fixture's page is not Arrow".into());
        };
        let batch = source.batches().first().ok_or("an empty page")?;
        let origin = runtime.grid.source_row(2);
        let one = batch.slice(origin, 1);
        let at = one.schema().index_of(&key).map_err(|error| error.to_string())?;
        let new_key: ArrayRef = match one.column(at).data_type() {
            arrow_schema::DataType::Int64 => Arc::new(Int64Array::from(vec![9001])),
            arrow_schema::DataType::Utf8 => Arc::new(StringArray::from(vec!["9001"])),
            other => return Err(format!("the key column is {other}")),
        };
        let mut columns = one.columns().to_vec();
        columns[at] = new_key;
        let fresh = RecordBatch::try_new(one.schema(), columns).map_err(|error| error.to_string())?;
        this.finish_in_place(tab_id, plan, Some(fresh), Vec::new(), rows, cx);
        Ok(())
    });
    outcome
}

/// Runs the tasks until `done` holds for the Data Compare tab (its reads and its compare run on worker threads).
fn sweep_data_compare_wait(c: &mut SweepCapture, what: &str, done: impl Fn(&crate::app::data_compare::Snapshot) -> bool) -> Result<(), String> {
    for _ in 0..40 {
        if c.with_app(|this, _, cx| this.data_compares.values().next().is_some_and(|view| done(&view.read(cx).snapshot(cx)))) {
            return Ok(());
        }
        c.settle();
    }
    Err(format!("Data Compare: timed out waiting for {what}"))
}

/// The Data Compare tab over in-memory tables: `compared`, after a finished compare with some rows checked and the script
/// shown; else the options and the target before a run.
fn sweep_data_compare(c: &mut SweepCapture, compared: bool) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| this.open_scenario_data_compare(window, cx));
    sweep_data_compare_wait(c, "the source to be read", |snapshot| snapshot.source_ready && !snapshot.tables_loading)?;
    c.data_compare_view(|view, window, cx| view.scenario_pick_target(window, cx));
    sweep_data_compare_wait(c, "the target to be read", |snapshot| snapshot.target_ready && !snapshot.tables_loading)?;
    if !compared {
        c.data_compare_view(|view, window, cx| view.scenario_options(window, cx));
        c.settle();
        return c.shot_all(&name);
    }
    c.data_compare_view(|view, window, cx| view.scenario_compare(window, cx));
    sweep_data_compare_wait(c, "the compare to end", |snapshot| snapshot.ready)?;
    c.data_compare_view(|view, _, cx| view.scenario_script(cx));
    sweep_data_compare_wait(c, "the script to be built", |snapshot| snapshot.script.is_some())?;
    c.settle();
    c.shot_all(&name)
}

/// The Data Compare tab in the scope of many tables over in-memory schemas: the list of pairs with every pair ticked and compared, the
/// differences of the `orders` pair in the grid, and (`script`) the script of the ticked pairs.
fn sweep_data_compare_many(c: &mut SweepCapture, script: bool) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| this.open_scenario_data_compare(window, cx));
    sweep_data_compare_wait(c, "the source to be read", |snapshot| snapshot.source_ready && !snapshot.tables_loading)?;
    c.data_compare_view(|view, window, cx| view.scenario_pick_target(window, cx));
    sweep_data_compare_wait(c, "the target to be read", |snapshot| snapshot.target_ready && !snapshot.tables_loading)?;
    c.data_compare_view(|view, window, cx| view.scenario_tables(window, cx));
    sweep_data_compare_wait(c, "the pairs to be listed", |snapshot| !snapshot.pairs_loading && !snapshot.pairs.is_empty())?;
    c.data_compare_view(|view, _, cx| view.scenario_tick_all(cx));
    c.data_compare_view(|view, window, cx| view.scenario_compare(window, cx));
    sweep_data_compare_wait(c, "the run to end", |snapshot| !snapshot.running && snapshot.pairs.iter().filter(|pair| pair.2).all(|pair| !matches!(pair.3, crate::app::data_compare::core::pairing::PairStatus::Pending)))?;
    let orders = c.with_app(|this, _, cx| this.data_compares.values().next().map(|view| view.read(cx).snapshot(cx)).and_then(|snapshot| snapshot.pairs.iter().position(|pair| pair.0.as_deref() == Some("orders"))));
    c.data_compare_view(|view, _, cx| view.scenario_show_pair(orders.unwrap_or(0), cx));
    sweep_data_compare_wait(c, "the pair to be shown", |snapshot| snapshot.tally.is_some() && !snapshot.running)?;
    if script {
        c.data_compare_view(|view, _, cx| view.scenario_many_script(cx));
        sweep_data_compare_wait(c, "the script to be built", |snapshot| snapshot.script.is_some())?;
    }
    c.settle();
    c.shot_all(&name)
}

/// The Data Compare tab in the scope of two queries: typed, their columns read, the key chosen and the result compared.
fn sweep_data_compare_queries(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| this.open_scenario_data_compare(window, cx));
    sweep_data_compare_wait(c, "the source to be read", |snapshot| snapshot.source_ready && !snapshot.tables_loading)?;
    c.data_compare_view(|view, window, cx| view.scenario_pick_target(window, cx));
    sweep_data_compare_wait(c, "the target to be read", |snapshot| snapshot.target_ready && !snapshot.tables_loading)?;
    c.data_compare_view(|view, window, cx| view.scenario_queries(window, cx));
    c.settle();
    c.data_compare_view(|view, _, cx| view.scenario_read_columns(cx));
    sweep_data_compare_wait(c, "the columns to be read", |snapshot| snapshot.query_columns.is_some())?;
    c.data_compare_view(|view, window, cx| view.scenario_compare(window, cx));
    sweep_data_compare_wait(c, "the compare to end", |snapshot| snapshot.ready)?;
    c.settle();
    c.shot_all(&name)
}

/// The Postgres fixture's `orders` table opened in a table-data tab, the way the sidebar does it.
fn sweep_open_orders(c: &mut SweepCapture) {
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        let row = this.navigator.visible_rows().into_iter().find(|row| row.label == "orders").expect("the orders row");
        this.handle_navigator_open(&row, cx);
    });
    c.settle();
}

/// B1: `orders` with a foreign key on `name` (two targets) and one key of another table pointing at it, a cell of `name`
/// right-clicked: the link entries in the cell menu, and the link icon in the header of the key column.
fn sweep_fk_nav(c: &mut SweepCapture) -> Result<(), String> {
    use engine_driver_api::sql::{TableColumn, TableForeignKey, TableProperties};
    let key = |name: &str, table: &str, columns: &[&str], target: &str, target_columns: &[&str]| TableForeignKey {
        name: name.into(),
        table: table.into(),
        columns: columns.iter().map(|column| (*column).to_owned()).collect(),
        referenced_table: target.into(),
        referenced_columns: target_columns.iter().map(|column| (*column).to_owned()).collect(),
        on_update: None,
        on_delete: None,
        definition: None,
    };
    sweep_open_orders(c);
    c.with_app(|this, _, cx| {
        let tab_id = this.active_id();
        let column = |name: &str, data_type: &str| TableColumn { name: name.into(), data_type: data_type.into(), ..TableColumn::default() };
        let props = TableProperties {
            columns: vec![column("id", "bigint"), column("name", "text"), column("status", "text")],
            foreign_keys: Some(vec![
                key("orders_name_fk", "public.orders", &["name"], "public.customers", &["name"]),
                key("orders_name_account_fk", "public.orders", &["name"], "public.accounts", &["owner"]),
            ]),
            references: Some(vec![key("lines_order_fk", "public.order_lines", &["id"], "public.orders", &["id"])]),
            ..TableProperties::default()
        };
        let panel = &mut this.workspace.runtime_mut(tab_id).unwrap().columns_panel;
        let key = panel.props.key.clone().expect("the keys were asked for when the result showed");
        assert!(panel.props.finish(&key, Ok(props)));
        this.notify_tab(tab_id, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&format!("{name}-header"), c.handle)?;
    // The `id` column, third row: the rows that point at this one.
    c.mouse(420.0, 252.0, gpui::MouseButton::Right);
    c.shot(&format!("{name}-id"), c.handle)?;
    c.key("escape");
    // The `name` column, third row.
    c.mouse(540.0, 252.0, gpui::MouseButton::Right);
    c.shot(&name, c.handle)
}

/// B6: two cells of `status` selected, the cell menu (Compare Values), then the diff in the Compare tab of the Value panel, which starts
/// in one column (`unified`; else Split is switched on) at the right, or at the bottom.
fn sweep_compare_values(c: &mut SweepCapture, unified: bool, bottom: bool) -> Result<(), String> {
    sweep_open_orders(c);
    let name = c.name.clone();
    c.mouse(740.0, 253.0, gpui::MouseButton::Left);
    c.mouse_with(740.0, 279.0, gpui::MouseButton::Left, gpui::Modifiers::shift());
    c.mouse_with(740.0, 279.0, gpui::MouseButton::Right, Default::default());
    if !unified && !bottom {
        c.shot(&format!("{name}-menu"), c.handle)?;
        c.key("escape");
    }
    c.with_app(|this, _, cx| {
        let tab_id = this.active_id();
        this.compare_grid_values(tab_id, cx);
    });
    sweep_wait_panel_compare(c);
    if !unified {
        c.with_app(|this, _, cx| {
            let tab_id = this.active_id();
            this.set_compare_split(crate::app::ddl_compare::CompareKey::Panel(tab_id), true, cx);
        });
        c.settle();
    }
    if bottom {
        c.with_app(|this, _, cx| {
            let tab_id = this.active_id();
            this.set_cell_detail_placement(tab_id, CellDetailPlacement::Bottom, cx);
        });
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// The delta chip of a values compare on `orders`: rows 0 and 1 of `column` (4 is `created`, a date; 5 is `score`, a float), or the cell of
/// row 0 against the clipboard `clipboard`.
fn sweep_compare_delta(c: &mut SweepCapture, column: usize, clipboard: Option<&str>) -> Result<(), String> {
    sweep_open_orders(c);
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        let selection = this.av().grid_ui.selection.clone();
        selection.borrow_mut().select(CellPosition { row: 0, column });
        if clipboard.is_none() {
            selection.borrow_mut().extend_to(CellPosition { row: 1, column });
        }
        let tab_id = this.active_id();
        match clipboard {
            Some(text) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned()));
                this.compare_grid_with_clipboard(tab_id, None, cx);
            }
            None => this.compare_grid_values(tab_id, cx),
        }
    });
    sweep_wait_panel_compare(c);
    c.shot(&name, c.handle)
}

/// Compare with Original on `orders`: a staged edit of row 1, column 1, the cell menu that offers it, then the panel.
fn sweep_compare_original(c: &mut SweepCapture) -> Result<(), String> {
    sweep_open_orders(c);
    let name = c.name.clone();
    let editor = c.with_app(|this, window, cx| {
        let tab_id = this.active_id();
        this.begin_inline_edit(tab_id, 1, 1, window, cx);
        this.av().grid_ui.inline_edit.as_ref().map(|edit| edit.editor.clone())
    });
    let editor = editor.ok_or("no inline editor")?;
    c.cx.update_window(c.handle, |_, window, app| match (editor.as_input(), editor.as_textarea()) {
        (Some(input), _) => input.update(app, |state, cx| state.set_value("an edited value", window, cx)),
        (_, Some(area)) => area.update(app, |state, cx| state.set_value("an edited value", window, cx)),
        _ => {}
    })
    .map_err(|error| error.to_string())?;
    c.with_app(|this, window, cx| {
        let tab_id = this.active_id();
        this.commit_inline_edit(tab_id, InlineEditExit::Submit, Some(window), cx);
        this.av().grid_ui.selection.borrow_mut().select(CellPosition { row: 1, column: 1 });
        this.compare_grid_with_original(tab_id, cx);
    });
    sweep_wait_panel_compare(c);
    c.shot(&name, c.handle)
}

/// Mark for Compare on `orders` row 1, column 1, then Compare with Marked on row 3: the marked cell keeps its outline.
fn sweep_compare_marked(c: &mut SweepCapture) -> Result<(), String> {
    sweep_open_orders(c);
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        let tab_id = this.active_id();
        this.av().grid_ui.selection.borrow_mut().select(CellPosition { row: 1, column: 1 });
        this.mark_grid_value(tab_id, cx);
        this.av().grid_ui.selection.borrow_mut().select(CellPosition { row: 3, column: 1 });
        this.compare_grid_with_marked(tab_id, cx);
    });
    sweep_wait_panel_compare(c);
    c.shot(&name, c.handle)
}

/// Runs until the compare of the Value panel has its diff.
fn sweep_wait_panel_compare(c: &mut SweepCapture) {
    for _ in 0..20 {
        c.settle();
        if c.with_app(|this, _, _| this.panel_compares.values().any(|panel| panel.state.values.as_ref().is_some_and(|values| values.result.is_some()))) {
            break;
        }
    }
}

/// The footer of `orders` with the dates of `created` (rows 0 to 5) and the floats of `score` selected: the numbers and the span of the
/// dates, side by side.
fn sweep_footer_span(c: &mut SweepCapture) -> Result<(), String> {
    sweep_open_orders(c);
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        let selection = this.av().grid_ui.selection.clone();
        selection.borrow_mut().select(CellPosition { row: 0, column: 4 });
        selection.borrow_mut().extend_to(CellPosition { row: 5, column: 5 });
        cx.notify();
    });
    c.settle();
    c.shot(&name, c.handle)
}

/// A PostgreSQL server with a blocking chain for the Process List: 201 holds, 202 waits on it, 203 on 202.
struct SweepBlockingServer;

impl crate::app::process_list::ProcessSession for SweepBlockingServer {
    fn rows(&mut self, sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let row = |cells: &[&str]| -> Vec<Option<String>> { cells.iter().map(|cell| Some((*cell).to_owned())).collect() };
        if sql.contains("server_version_num") {
            return Ok(vec![row(&["170002"])]);
        }
        if sql.starts_with("SELECT l.locktype") {
            return Ok(vec![
                row(&["transactionid", "", "ShareLock", "false", "194203", "2026-12-02 13:12:31"]),
                row(&["relation", "accounts", "RowExclusiveLock", "true", "", ""]),
                row(&["tuple", "accounts", "ExclusiveLock", "true", "page 0, tuple 3", ""]),
            ]);
        }
        let session = |pid: &str, user: &str, database: &str, state: &str, seconds: &str, own: &str, query: &str, blocked_by: &str| {
            row(&[pid, user, database, "psql", "10.0.0.5", state, "", "", "2026-11-06 09:00:00", "", "2026-11-06 09:01:00", seconds, own, query, blocked_by])
        };
        Ok(vec![
            session("201", "app", "shop", "idle in transaction", "300", "false", "UPDATE accounts SET balance = 0 WHERE id = 1", ""),
            session("202", "app", "shop", "active", "20", "false", "UPDATE accounts SET balance = 1 WHERE id = 1", "201"),
            session("203", "reporting", "shop", "active", "10", "false", "UPDATE accounts SET balance = 2 WHERE id = 1", "202"),
            session("204", "etl", "warehouse", "active", "5", "false", "SELECT count(*) FROM orders", ""),
            session("206", "tablex", "warehouse", "active", "0.001", "true", "SELECT pid FROM pg_stat_activity", ""),
        ])
    }

    fn run(&mut self, _: &str) -> Result<(), crate::sql_account::catalog::ReadError> {
        Ok(())
    }
}

/// B2: the Process List with its Blocked by column, as the blocking tree, and with the Locks pane of the waiting session.
fn sweep_process_list(c: &mut SweepCapture, mode: &str) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        this.process_list_injected = Some(Arc::new(|| -> Box<dyn crate::app::process_list::ProcessSession> { Box::new(SweepBlockingServer) })
            as Arc<crate::app::process_list::InjectedSession>);
        this.open_process_list(crate::ui_fixture::POSTGRES_ID, window, cx);
    });
    for _ in 0..10 {
        c.settle();
    }
    let view = c.with_app(|this, _, _| this.process_lists.values().next().cloned().expect("a Process List tab"));
    match mode {
        "tree" => {
            c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.set_tree(true, cx))).unwrap();
        }
        _ => {
            c.mouse(SWEEP_PL_X, SWEEP_PL_ROW_Y, gpui::MouseButton::Left);
            c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.set_locks_open(true, cx))).unwrap();
        }
    }
    for _ in 0..10 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// What MongoDB (`$currentOp`) and Redis (`CLIENT LIST`) answer a Process List.
struct SweepNoSqlServer {
    redis: bool,
}

impl crate::app::process_list::ProcessSession for SweepNoSqlServer {
    fn rows(&mut self, _: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let row = |cells: &[&str]| -> Vec<Option<String>> { cells.iter().map(|cell| Some((*cell).to_owned())).collect() };
        if self.redis {
            let clients = [
                ("id=21 addr=10.0.4.12:51022 laddr=10.0.4.2:6379 fd=11 name=checkout-api age=86400 idle=0 flags=N db=0 cmd=get user=app", "0"),
                ("id=22 addr=10.0.4.13:51630 laddr=10.0.4.2:6379 fd=12 name=checkout-api age=86390 idle=1 flags=N db=0 cmd=set user=app", "0"),
                ("id=35 addr=10.0.5.7:40118 laddr=10.0.4.2:6379 fd=14 name=email-worker age=7200 idle=7200 flags=b db=2 cmd=blpop user=worker", "0"),
                ("id=41 addr=10.0.5.9:40222 laddr=10.0.4.2:6379 fd=15 name=metrics age=3600 idle=2 flags=N db=0 cmd=hgetall user=readonly", "0"),
                ("id=58 addr=10.0.6.20:33900 laddr=10.0.4.2:6379 fd=17 name= age=420 idle=420 flags=N db=1 cmd=expire user=default", "0"),
                ("id=63 addr=192.168.1.40:52144 laddr=10.0.4.2:6379 fd=18 name= age=5 idle=0 flags=N db=0 cmd=client|list user=default", "1"),
            ];
            return Ok(clients.iter().map(|(line, own)| row(&[line, own])).collect());
        }
        let ops = [
            r#"{"opid":104233,"active":true,"client":"10.0.2.15:49222","appName":"orders-api","effectiveUsers":[{"user":"orders_app","db":"admin"}],"microsecs_running":18400000,"op":"query","ns":"shop.orders","command":{"find":"orders","filter":{"status":"open","region":"eu"},"sort":{"createdAt":-1}},"waitingForLock":false}"#,
            r#"{"opid":104290,"active":true,"client":"10.0.2.16:49310","appName":"orders-api","effectiveUsers":[{"user":"orders_app","db":"admin"}],"microsecs_running":2300000,"op":"update","ns":"shop.carts","command":{"q":{"_id":"c-9981"},"u":{"$set":{"state":"paid"}}},"waitingForLock":true}"#,
            r#"{"opid":104301,"active":true,"client":"10.0.3.8:58002","appName":"reports","effectiveUsers":[{"user":"analyst","db":"admin"}],"microsecs_running":950000,"op":"command","ns":"shop.events","command":{"aggregate":"events","pipeline":[{"$match":{"type":"view"}},{"$group":{"_id":"$page","n":{"$sum":1}}}]},"waitingForLock":false}"#,
            r#"{"opid":104312,"active":true,"client":"192.168.1.40:52210","appName":"tablex","effectiveUsers":[{"user":"admin","db":"admin"}],"microsecs_running":400,"op":"command","ns":"admin.$cmd.aggregate","command":{"aggregate":1,"pipeline":[{"$currentOp":{"allUsers":true,"idleConnections":true}}]}}"#,
            r#"{"opid":103877,"active":false,"client":"10.0.2.15:49100","appName":"orders-api","effectiveUsers":[{"user":"orders_app","db":"admin"}],"op":"none","ns":""}"#,
        ];
        Ok(ops.iter().map(|op| row(&[op])).collect())
    }

    fn run(&mut self, _: &str) -> Result<(), crate::sql_account::catalog::ReadError> {
        Ok(())
    }
}

/// v0.1.19: the Process List of a MongoDB server (its operations, one waiting for a lock) and of a Redis server (its clients, one blocked).
fn sweep_processes(c: &mut SweepCapture, redis: bool) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        this.process_list_injected = Some(Arc::new(move || -> Box<dyn crate::app::process_list::ProcessSession> { Box::new(SweepNoSqlServer { redis }) })
            as Arc<crate::app::process_list::InjectedSession>);
        this.open_process_list(if redis { crate::ui_fixture::REDIS_ID } else { crate::ui_fixture::MONGO_ID }, window, cx);
    });
    for _ in 0..10 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// The Redis fixture's connection is one to a cluster from now on.
fn sweep_redis_cluster_uri(this: &mut crate::app::AppRoot) {
    for saved in this.saved_connections.iter_mut().filter(|saved| saved.matches_id(crate::ui_fixture::REDIS_ID)) {
        saved.uri = "redis://cache-1.example.com:7000?mode=cluster&nodes=cache-2.example.com:7000,cache-3.example.com:7000".into();
    }
}

/// v0.1.19: the Mode select of a Redis connection's form. `steps` 0 is the dropdown open on Standalone; 1 and 2 pick Sentinel and
/// Cluster with the keyboard (the dropdown opens on the selection, each key moves it one entry), so the form is the one of that mode.
fn sweep_v019_redis_mode(c: &mut SweepCapture, steps: usize) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| {
        let saved = this.saved_connections.iter().find(|saved| saved.matches_id(crate::ui_fixture::REDIS_ID)).cloned();
        this.open_connection_dialog(saved, window, cx);
    });
    c.settle();
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the dialog did not open")?;
    c.cx.update_window(c.handle, |_, window, cx| inputs.focus_redis_mode_for_capture(window, cx)).expect("the window is open");
    c.settle();
    // The first key opens the dropdown; each of the others moves one entry; Enter confirms.
    c.key("down");
    for _ in 0..steps {
        c.key("down");
    }
    if steps > 0 {
        c.key("enter");
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// v0.1.19: the key browser of a connection to a cluster: its address names the seed nodes, and its one database lists the keys of every
/// master (the fixture's server answers as the driver does for one).
fn sweep_v019_redis_cluster_keys(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    c.with_app(|this, _, cx| {
        sweep_redis_cluster_uri(this);
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::REDIS_ID.into() });
        this.navigator.toggle_expansion(&NavigatorNodeId::Provider { connection: crate::ui_fixture::REDIS_ID.into(), node: "database:0".into() });
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// v0.1.19: the Process List of a cluster: the clients of each node, a client's address followed by the node it is connected to.
fn sweep_v019_redis_cluster_processes(c: &mut SweepCapture) -> Result<(), String> {
    struct Cluster;
    impl crate::app::process_list::ProcessSession for Cluster {
        fn rows(&mut self, _: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
            let lines = [
                "node=10.0.4.2:7000 id=21 addr=10.0.4.12:51022 name=checkout-api age=86400 idle=0 flags=N db=0 cmd=get user=app",
                "node=10.0.4.2:7000 id=63 addr=192.168.1.40:52144 name=tablex age=5 idle=0 flags=N db=0 cmd=client|list user=default",
                "node=10.0.4.3:7001 id=64 addr=192.168.1.40:52150 name=tablex age=5 idle=0 flags=N db=0 cmd=client|list user=default",
                "node=10.0.4.3:7001 id=21 addr=10.0.4.13:51630 name=checkout-api age=86390 idle=1 flags=N db=0 cmd=set user=app",
                "node=10.0.4.3:7001 id=35 addr=10.0.5.7:40118 name=email-worker age=7200 idle=7200 flags=b db=0 cmd=blpop user=worker",
                "node=10.0.4.4:7002 id=9 addr=10.0.5.9:40222 name=metrics age=3600 idle=2 flags=N db=0 cmd=hgetall user=readonly",
            ];
            // The app's own client of each node is the one named `tablex`.
            Ok(lines.iter().map(|line| vec![Some((*line).to_owned()), Some(if line.contains("name=tablex") { "1" } else { "0" }.to_owned())]).collect())
        }

        fn run(&mut self, _: &str) -> Result<(), crate::sql_account::catalog::ReadError> {
            Ok(())
        }
    }
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        sweep_redis_cluster_uri(this);
        this.process_list_injected = Some(Arc::new(|| -> Box<dyn crate::app::process_list::ProcessSession> { Box::new(Cluster) }) as Arc<crate::app::process_list::InjectedSession>);
        this.open_process_list(crate::ui_fixture::REDIS_ID, window, cx);
    });
    for _ in 0..10 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

const SWEEP_PL_X: f32 = 700.0;
const SWEEP_PL_ROW_Y: f32 = 277.0;

/// A Db2 server for the Process List: a session that waits for a request holding a row lock, one that waits on it, and a long report.
struct SweepDb2Server;

impl crate::app::process_list::ProcessSession for SweepDb2Server {
    fn rows(&mut self, sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let row = |cells: &[&str]| -> Vec<Option<String>> { cells.iter().map(|cell| Some((*cell).to_owned())).collect() };
        if sql.contains("MON_LOCKWAITS") {
            return Ok(vec![row(&["32", "31", "42", "SHOP.ORDERS", "", "ROW", "row"])]);
        }
        // handle, user, state, host, application, connected, elapsed seconds, own, activity state, statement.
        let session = |handle: &str, user: &str, state: &str, application: &str, seconds: &str, own: &str, activity: &str, query: &str| {
            row(&[handle, user, state, "10.0.0.5", application, "2026-12-08 09:00:00", seconds, own, activity, query])
        };
        Ok(vec![
            session("31", "SHOP_APP", "UOWWAIT", "java", "0", "0", "", ""),
            session("32", "SHOP_APP", "UOWEXEC", "java", "42", "0", "LOCK WAIT", "UPDATE shop.orders SET status = 'paid' WHERE id = 1001"),
            session("33", "REPORTING", "UOWEXEC", "db2jcc_application", "310", "0", "EXECUTING", "SELECT c.name, COUNT(*) FROM shop.orders o JOIN shop.customers c ON c.id = o.customer_id GROUP BY c.name"),
            session("35", "DB2INST1", "UOWEXEC", "tablex", "0", "1", "EXECUTING", "SELECT VARCHAR(c.APPLICATION_HANDLE) FROM TABLE(MON_GET_CONNECTION(CAST(NULL AS BIGINT), -2)) c"),
        ])
    }

    fn run(&mut self, _: &str) -> Result<(), crate::sql_account::catalog::ReadError> {
        Ok(())
    }
}

/// The fixture's PostgreSQL connection made a Db2 one (the kind decides what the Process List and the dashboard read).
fn sweep_make_db2(c: &mut SweepCapture) {
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Db2;
        saved.name = "Db2 sales".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    c.settle();
}

/// The Process List of a Db2 database: the sessions of `MON_GET_CONNECTION`, the one that waits on a lock with its blocker.
fn sweep_db2_processes(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_db2(c);
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        this.process_list_injected = Some(Arc::new(|| -> Box<dyn crate::app::process_list::ProcessSession> { Box::new(SweepDb2Server) })
            as Arc<crate::app::process_list::InjectedSession>);
        this.open_process_list(crate::ui_fixture::POSTGRES_ID, window, cx);
    });
    for _ in 0..10 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// What a PostgreSQL catalog answers about a partitioned `orders` (range, with a sub-partitioned year and a default partition).
struct SweepPartitionCatalog;

impl crate::sql_account::catalog::CatalogSession for SweepPartitionCatalog {
    fn rows(&mut self, sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let rows = |lines: &[&[&str]]| -> crate::sql_account::catalog::TextRows {
            lines.iter().map(|line| line.iter().map(|cell| (!cell.is_empty()).then(|| (*cell).to_owned())).collect()).collect()
        };
        Ok(if sql.contains("c.relkind = 'p'") {
            rows(&[&["orders"]])
        } else if sql.contains("pg_get_partkeydef") {
            rows(&[&["RANGE (created)"]])
        } else if sql.contains("pg_inherits") && sql.contains("\"orders_2024\"") {
            rows(&[&["public", "orders_2024_h1", "r", "FOR VALUES FROM ('2024-01-01') TO ('2024-07-01')", "5", "8192", "false"]])
        } else if sql.contains("pg_inherits") && sql.contains("\"orders\"") {
            rows(&[
                &["public", "orders_2023", "r", "FOR VALUES FROM ('2023-01-01') TO ('2024-01-01')", "1200000", "47185920", "false"],
                &["public", "orders_2024", "p", "FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')", "-1", "8192", "false"],
                &["public", "orders_default", "r", "DEFAULT", "10", "8192", "true"],
            ])
        } else {
            Vec::new()
        })
    }
}

fn sweep_partition_id(item: Option<&str>) -> NavigatorNodeId {
    use crate::navigator::TableFolder;
    let pg = crate::ui_fixture::POSTGRES_ID;
    match item {
        Some(item) => NavigatorNodeId::TableItem { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into(), folder: TableFolder::Partitions, item: item.into() },
        None => NavigatorNodeId::TableFolder { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into(), folder: TableFolder::Partitions },
    }
}

/// B3 on the Postgres fixture with `orders` partitioned: the tree with the Partitions folder open (`tree`), the Properties
/// sub-tab (`properties`), the Attach dialog (`attach`), the review of a Detach (`detach`).
fn sweep_partitions(c: &mut SweepCapture, mode: &str) -> Result<(), String> {
    use crate::app::object_actions::ObjectMenuItem;
    let name = c.name.clone();
    c.with_app(|this, _, cx| {
        this.table_stats_injected = Some(Arc::new(|_: Option<&str>| -> Box<dyn crate::sql_account::catalog::CatalogSession + Send> { Box::new(SweepPartitionCatalog) })
            as Arc<crate::app::accounts::InjectedCatalog>);
        if mode != "properties" {
            this.seed_connection_tree_scenario();
            this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
            this.navigator_ui.generation = this.navigator.generation();
        }
        cx.notify();
    });
    c.settle();
    if mode == "properties" {
        sweep_open_orders(c);
        c.with_app(|this, _, cx| {
            let tab_id = this.active_id();
            let row = |name: &str, bound: &str, rows: u64, size: u64, partitioned: bool| crate::partitions::PartitionRow {
                schema: "public".into(),
                name: name.into(),
                method: "RANGE".into(),
                bound: bound.into(),
                partitioned,
                rows: Some(rows),
                data: Some(size),
                ..Default::default()
            };
            let rows = vec![
                row("orders_2023", "FOR VALUES FROM ('2023-01-01') TO ('2024-01-01')", 1_200_000, 47_185_920, false),
                row("orders_2024", "FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')", 0, 8192, true),
                row("orders_default", "DEFAULT", 10, 8192, false),
            ];
            let runtime = this.workspace.runtime_mut(tab_id).unwrap();
            runtime.columns_panel.presentation = crate::columns_panel::Presentation::Columns;
            let key = runtime.columns_panel.props.key.clone().expect("the properties were asked for");
            runtime.columns_panel.props.set_partitions(&key, Some(Arc::new(rows)));
            this.notify_tab(tab_id, cx);
        });
        c.settle();
        c.with_app(|this, window, cx| {
            let tab_id = this.active_id();
            this.select_properties_tab(tab_id, crate::columns_panel::PropertiesTab::Partitions, window, cx);
        });
        for _ in 0..4 {
            c.settle();
        }
        return c.shot(&name, c.handle);
    }
    for label in ["orders", "Partitions"] {
        for _ in 0..8 {
            c.settle();
        }
        c.with_app(|this, _, cx| {
            if let Some(row) = this.navigator.visible_rows().into_iter().find(|row| row.label == label) {
                this.handle_navigator_disclosure(&row, cx);
            }
        });
    }
    // A fixture connection has no catalog to read: hand the folder's load to the injected one.
    c.with_app(|this, _, cx| {
        let request = crate::navigator::LoadRequest::TableFolder {
            connection: crate::ui_fixture::POSTGRES_ID.into(),
            database: "warehouse".into(),
            schema: "public".into(),
            object: "orders".into(),
            folder: crate::navigator::TableFolder::Partitions,
        };
        if let Some(generation) = this.navigator.load_generation(&request) {
            this.dispatch_partitions_load(&request, generation, cx);
        }
    });
    for _ in 0..8 {
        c.settle();
    }
    c.with_app(|this, _, cx| {
        if let Some(row) = this.navigator.visible_rows().into_iter().find(|row| row.label == "orders_2024") {
            this.handle_navigator_disclosure(&row, cx);
        }
    });
    for _ in 0..4 {
        c.settle();
    }
    match mode {
        "attach" | "detach" => {
            let (item, id) = if mode == "attach" { (ObjectMenuItem::AttachPartition, sweep_partition_id(None)) } else { (ObjectMenuItem::DetachPartition, sweep_partition_id(Some("orders_2023"))) };
            c.with_app(|this, window, cx| this.run_object_menu_item(item, &id, window, cx));
            for _ in 0..8 {
                c.settle();
            }
            if mode == "attach" {
                c.type_text("orders_2025");
            }
        }
        _ => {}
    }
    c.shot(&name, c.handle)
}

/// A Redis session for the Slowlog and Pub/Sub tabs: a log, and (once something is subscribed) a few messages.
/// The second flag: the log is a cluster's (each entry says its master).
struct SweepRedis(bool, bool);

impl crate::app::redis_session::RedisSession for SweepRedis {
    fn slowlog_summary(&mut self) -> Result<crate::app::redis_session::SlowlogSummary, crate::sql_account::catalog::ReadError> {
        Ok(crate::app::redis_session::SlowlogSummary { len: 4, threshold_us: Some(10_000), max_len: Some(128) })
    }

    fn slowlog_entries(&mut self, _: u64) -> Result<Vec<crate::app::redis_session::SlowlogEntry>, crate::sql_account::catalog::ReadError> {
        let cluster = self.1;
        let entry = |id: i64, duration_us: i64, command: &str, client: &str, name: Option<&str>| crate::app::redis_session::SlowlogEntry {
            node: cluster.then(|| format!("10.0.4.{}:700{}", 2 + id % 3, id % 3)),
            id,
            time_ms: 1_764_000_000_000 + id * 61_000,
            duration_us,
            command: command.into(),
            client: Some(client.into()),
            client_name: name.map(str::to_owned),
        };
        Ok(vec![
            entry(3, 12_400, "KEYS session:*", "10.0.0.7:51842", None),
            entry(2, 250_300, "SORT mylist BY nosort LIMIT 0 5000", "10.0.0.9:40112", Some("worker")),
            entry(1, 31_000, "HGETALL user:1042:profile", "10.0.0.7:51866", Some("api")),
            entry(0, 10_200, "SET report:2026-12 \"a long value that goes on\"", "10.0.0.12:33004", None),
        ])
    }

    fn slowlog_reset(&mut self) -> Result<u64, crate::sql_account::catalog::ReadError> {
        Ok(0)
    }

    fn pubsub_poll(&mut self, request: &crate::app::redis_session::PollRequest) -> Result<crate::app::redis_session::PollReply, crate::sql_account::catalog::ReadError> {
        if self.0 || (request.subscribe.is_empty() && request.psubscribe.is_empty()) {
            std::thread::sleep(Duration::from_millis(15));
            return Ok(Default::default());
        }
        self.0 = true;
        let message = |seq: i64, channel: &str, pattern: Option<&str>, payload: &str| crate::app::redis_session::PubMessage {
            seq,
            received_ms: 1_764_000_000_000 + seq * 1500,
            pattern: pattern.map(str::to_owned),
            channel: channel.into(),
            preview: crate::app::redis_session::preview_of(payload.as_bytes()),
            payload: payload.as_bytes().to_vec(),
            truncated: false,
        };
        Ok(crate::app::redis_session::PollReply {
            messages: vec![
                message(1, "orders:created", None, "{\"id\":1042,\"total\":18.5,\"items\":[{\"sku\":\"A-1\",\"qty\":2}]}"),
                message(2, "orders:created", None, "{\"id\":1043,\"total\":7.25,\"items\":[]}"),
                message(3, "orders:paid", None, "1042"),
                message(4, "orders:paid", None, "1043"),
            ],
            dropped: 0,
        })
    }

    fn publish(&mut self, _: &str, _: &str) -> Result<i64, crate::sql_account::catalog::ReadError> {
        Ok(1)
    }
}

/// B4: the Slowlog tab (`slowlog`), the empty Pub/Sub tab (`pubsub-empty`), Pub/Sub subscribed to `orders:*` with the messages in
/// and one of them selected (`pubsub`).
fn sweep_redis_panel(c: &mut SweepCapture, mode: &str) -> Result<(), String> {
    let name = c.name.clone();
    let cluster = mode.ends_with("-cluster");
    c.with_app(|this, window, cx| {
        if cluster {
            sweep_redis_cluster_uri(this);
        }
        this.redis_session_injected = Some(Arc::new(move || -> Box<dyn crate::app::redis_session::RedisSession> { Box::new(SweepRedis(false, cluster)) })
            as Arc<crate::app::redis_session::InjectedRedisSession>);
        if mode.starts_with("slowlog") {
            this.open_redis_slowlog(crate::ui_fixture::REDIS_ID, window, cx);
        } else {
            this.open_redis_pubsub(crate::ui_fixture::REDIS_ID, window, cx);
        }
    });
    for _ in 0..8 {
        c.settle();
    }
    if mode == "pubsub" {
        c.mouse(SWEEP_PS_INPUT.0, SWEEP_PS_INPUT.1, gpui::MouseButton::Left);
        c.type_text("orders:*");
        c.key("enter");
        for _ in 0..6 {
            c.settle();
        }
        c.mouse(700.0, SWEEP_PS_ROW_Y, gpui::MouseButton::Left);
    }
    c.shot(&name, c.handle)
}

const SWEEP_PS_INPUT: (f32, f32) = (384.0, 182.0);
const SWEEP_PS_ROW_Y: f32 = 257.0;

/// The bucket the GridFS sweeps open: a dozen files of every kind a preview tells apart.
struct SweepGridFs;

fn sweep_gridfs_png() -> Vec<u8> {
    let image = image::RgbaImage::from_fn(320, 200, |x, y| image::Rgba([(x * 255 / 319) as u8, (y * 255 / 199) as u8, 170, 255]));
    let mut bytes = Vec::new();
    image.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).expect("a PNG");
    bytes
}

fn sweep_gridfs_files() -> Vec<crate::app::gridfs::GridFile> {
    let file = |n: u32, name: &str, content_type: Option<&str>, length: u64, minutes: i64, metadata: Option<&str>| crate::app::gridfs::GridFile {
        id: serde_json::json!({ "$oid": format!("65a1f0c2e4b0a1b2c3{n:06x}") }),
        id_text: format!("65a1f0c2e4b0a1b2c3{n:06x}"),
        filename: name.into(),
        length,
        content_type: content_type.map(str::to_owned),
        upload_date_ms: Some(1_765_000_000_000 + minutes * 60_000),
        metadata: metadata.map(str::to_owned),
    };
    vec![
        file(1, "diagram.png", Some("image/png"), 18_432, 5, Some(r#"{"owner":"design","tags":["arch","v2"]}"#)),
        file(2, "invoice-2026-001.pdf", Some("application/pdf"), 482_113, 12, Some(r#"{"customer":"c-1042"}"#)),
        file(3, "invoice-2026-002.pdf", Some("application/pdf"), 391_870, 19, Some(r#"{"customer":"c-2210"}"#)),
        file(4, "notes.md", Some("text/markdown"), 1_212, 31, None),
        file(5, "orders-export.csv", Some("text/csv"), 8_428_300, 44, Some(r#"{"rows":120044}"#)),
        file(6, "photo-booth.jpg", Some("image/jpeg"), 2_904_221, 58, None),
        file(7, "release.zip", Some("application/zip"), 31_457_280, 73, Some(r#"{"version":"0.1.22"}"#)),
        file(8, "settings.json", Some("application/json"), 640, 90, None),
        file(9, "teaser.mp4", Some("video/mp4"), 104_857_600, 120, None),
        file(10, "thumbnail.webp", Some("image/webp"), 9_870, 150, None),
        file(11, "users.xml", Some("application/xml"), 5_160, 181, None),
        file(12, "wallpaper.png", Some("image/png"), 42_000_000, 240, None),
    ]
}

impl crate::app::gridfs::GridFsApi for SweepGridFs {
    fn list(&self, _: &crate::app::gridfs::ListQuery, _: &crate::app::gridfs::Transfer) -> Result<crate::app::gridfs::Listing, crate::app::gridfs::GridError> {
        let files = sweep_gridfs_files();
        let total = files.len() as u64;
        Ok(crate::app::gridfs::Listing { files, total: Some(total) })
    }

    fn download(&self, id: &serde_json::Value, destination: &std::path::Path, _: Option<u64>, _: &crate::app::gridfs::Transfer) -> Result<crate::app::gridfs::Downloaded, crate::app::gridfs::GridError> {
        let bytes = if id["$oid"].as_str().is_some_and(|oid| oid.ends_with("000001")) {
            sweep_gridfs_png()
        } else {
            let mut text = String::from("# Release notes\n\nGridFS files are listed, previewed and moved without loading them whole.\n\n");
            for line in 1..=60 {
                text.push_str(&format!("- item {line}: streamed chunk by chunk, {} bytes in this one\n", line * 261_120));
            }
            text.into_bytes()
        };
        std::fs::write(destination, &bytes).map_err(|error| crate::app::gridfs::GridError::Failed(error.to_string()))?;
        Ok(crate::app::gridfs::Downloaded { bytes: bytes.len() as u64, length: bytes.len() as u64, truncated: false })
    }

    fn upload(&self, _: &std::path::Path, _: &str, _: Option<&str>, _: bool, _: &crate::app::gridfs::Transfer) -> Result<(), crate::app::gridfs::GridError> {
        Ok(())
    }

    fn delete(&self, _: &[serde_json::Value], _: bool, _: &crate::app::gridfs::Transfer) -> Result<crate::app::gridfs::DeleteReport, crate::app::gridfs::GridError> {
        Ok(crate::app::gridfs::DeleteReport::default())
    }

    fn rename(&self, _: &serde_json::Value, _: &str, _: bool, _: &crate::app::gridfs::Transfer) -> Result<(), crate::app::gridfs::GridError> {
        Ok(())
    }
}

/// The GridFS tab of a bucket: a text file selected, an image selected, several selected, or a driver that is too old.
fn sweep_gridfs(c: &mut SweepCapture, mode: &str) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        if mode != "needs-driver" {
            this.gridfs_injected = Some(Arc::new(|| -> Arc<dyn crate::app::gridfs::GridFsApi> { Arc::new(SweepGridFs) }) as Arc<crate::app::gridfs::InjectedGridFs>);
        }
        let target = crate::app::gridfs::BucketTarget { connection: crate::ui_fixture::MONGO_ID.into(), database: "fixture_db_0".into(), bucket: "fs".into() };
        this.open_gridfs(&target, crate::app::gridfs::Start::Browse, window, cx);
    });
    for _ in 0..4 {
        c.settle();
    }
    let view = c.with_app(|this, _, _| this.gridfs_views.values().next().cloned().expect("a GridFS tab"));
    let rows: &[usize] = match mode {
        "text" => &[3],
        "image" => &[0],
        "selection" => &[1, 2, 6],
        _ => &[],
    };
    for (index, row) in rows.iter().enumerate() {
        c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.row_clicked(*row, index > 0, false, cx))).unwrap();
    }
    for _ in 0..6 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// What a server answers a Server Dashboard: one PostgreSQL statistics row, or an `INFO`. The tab's own first reading is this; the
/// 15 minutes of history behind it are fed in (`DashboardView::feed`), not waited for.
struct SweepDash;

/// The dashboard's clock in the sweep: five seconds on at every reading, moved past the fed history once it is in.
static SWEEP_DASH_NOW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

impl crate::app::dashboard::DashSession for SweepDash {
    fn rows(&mut self, sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let row = |cells: &[&str]| -> Vec<Option<String>> { cells.iter().map(|cell| Some((*cell).to_owned())).collect() };
        if sql.contains("server_version_num") {
            return Ok(vec![row(&["170002", "0"])]);
        }
        // The Replication section: these servers replicate nothing (no standby, no slot, no Always On, no Data Guard).
        if sql.contains("FROM pg_stat_replication") || sql.contains("FROM pg_replication_slots") || sql.contains("v$dataguard_stats") {
            return Ok(Vec::new());
        }
        if sql.contains("IsHadrEnabled") {
            return Ok(vec![row(&["0"])]);
        }
        if sql.contains("sys.dm_os_performance_counters") {
            return Ok(vec![
                row(&["SQLServer:SQL Statistics", "Batch Requests/sec", "9000000"]),
                row(&["SQLServer:Databases", "Transactions/sec", "4000000"]),
                row(&["SQLServer:Buffer Manager", "Page life expectancy", "5400"]),
                row(&["SQLServer:Buffer Manager", "Buffer cache hit ratio", "9980"]),
                row(&["SQLServer:Buffer Manager", "Buffer cache hit ratio base", "10000"]),
                row(&["SQLServer:General Statistics", "User Connections", "42"]),
                row(&["SQLServer:Memory Manager", "Total Server Memory (KB)", "8388608"]),
                row(&["sessions", "RUNNING", "5"]),
                row(&["sessions", "SLEEPING", "37"]),
                row(&["requests", "BLOCKED", "1"]),
            ]);
        }
        if sql.contains("v$sysstat") {
            return Ok(vec![
                row(&["user commits", "3000000"]),
                row(&["session logical reads", "900000000"]),
                row(&["physical reads cache", "5000000"]),
                row(&["sess_active", "6"]),
                row(&["sess_inactive", "31"]),
                row(&["sess_blocked", "1"]),
            ]);
        }
        if sql.starts_with("SELECT a.att_active") {
            return Ok(vec![row(&["9", "31", "2", "14", "5000000", "11", "4000000000", "900000", "40000", "90000000", "300000000", "40000000", "100000", "60000", "8000", "60000000", "80000000"])]);
        }
        if sql.contains("RDB$RELATION_FIELDS") {
            return Ok(vec![row(&["1"])]);
        }
        if sql.contains("SUM(MON$RECORD_WAITS)") {
            return Ok(vec![row(&["120"])]);
        }
        if sql.contains("MON_GET_DATABASE") {
            return Ok(vec![row(&["38", "6", "1000000", "5000", "100000000", "9000000", "1000000", "400000", "100000", "300", "2", "5", "40", "5000000000", "50000000", "2000000000", "6000000000"])]);
        }
        Ok(vec![row(&["4", "12", "1", "3.2", "998000", "4990", "99950000", "9995000", "999700", "399800", "99950", "999970000", "9999500", "5000000000", "0"])])
    }

    fn redis_info(&mut self) -> Result<String, crate::sql_account::catalog::ReadError> {
        Ok("connected_clients:12\r\nused_memory:50000000\r\ntotal_commands_processed:996000\r\nkeyspace_hits:899000\r\nkeyspace_misses:99700\r\ndb0:keys=4200,expires=0\r\n".into())
    }

    fn server_status(&mut self) -> Result<serde_json::Value, crate::sql_account::catalog::ReadError> {
        Err(crate::sql_account::catalog::ReadError::Malformed("the sweep has no MongoDB".into()))
    }
}

/// The fed history: 180 readings five seconds apart (15 minutes), with waves so every card has a line to look at.
fn sweep_dash_history(mode: &str) -> Vec<crate::app::dashboard::Sample> {
    use crate::app::dashboard::{Raw, Replication, Sample, Top};
    let (redis, gaps) = (mode == "redis", mode == "gaps");
    let (mut batches, mut transactions, mut lock_waits, mut deadlocks) = (9.0e6, 4.0e6, 2.0e4, 12.0);
    let (mut commits_o, mut rollbacks_o, mut executions, mut logical, mut physical_reads, mut physical_writes, mut redo, mut parses, mut hard) =
        (3.0e6, 2.0e3, 2.0e7, 9.0e8, 5.0e6, 2.0e6, 4.0e9, 8.0e6, 9.0e4);
    let (mut commits, mut rollbacks, mut returned, mut fetched, mut inserted, mut updated, mut deleted, mut hit, mut read) = (1.0e6, 5.0e3, 1.0e8, 1.0e7, 1.0e6, 4.0e5, 1.0e5, 1.0e9, 1.0e7);
    let (mut commands, mut hits, mut misses) = (1.0e6, 9.0e5, 1.0e5);
    let mut samples = Vec::new();
    for k in 1..=180u32 {
        let (t, at) = (f64::from(k), f64::from(k) * 5.0);
        let wave = |period: f64, amp: f64| (t / period).sin() * amp;
        let values: Vec<(&'static str, f64)> = if redis {
            commands += (900.0 + wave(9.0, 400.0)) * 5.0;
            hits += (800.0 + wave(7.0, 100.0)) * 5.0;
            misses += (60.0 + wave(5.0, 30.0)) * 5.0;
            vec![
                ("connected_clients", (12.0 + wave(13.0, 4.0)).round()),
                ("total_commands_processed", commands),
                ("used_memory", 5.0e7 + t * 2.0e5 + wave(17.0, 1.0e6)),
                ("keyspace_hits", hits),
                ("keyspace_misses", misses),
                ("keys", 4200.0 + t * 8.0),
            ]
        } else if mode == "mssql" {
            batches += (1800.0 + wave(8.0, 700.0)) * 5.0;
            transactions += (950.0 + wave(6.0, 350.0)) * 5.0;
            lock_waits += (6.0 + wave(9.0, 5.0)) * 5.0;
            deadlocks += if k % 61 == 0 { 1.0 } else { 0.0 };
            vec![
                ("sess_running", (5.0 + wave(7.0, 3.0)).round()),
                ("sess_sleeping", (37.0 + wave(11.0, 5.0)).round()),
                ("blocked", (0.5 + wave(15.0, 1.5)).round().max(0.0)),
                ("transactions", transactions),
                ("batch_requests", batches),
                ("buffer_hit", 99.6 + wave(13.0, 0.3)),
                ("page_life", 5400.0 + t * 12.0 + wave(9.0, 300.0)),
                ("user_connections", (42.0 + wave(12.0, 6.0)).round()),
                ("lock_waits", lock_waits),
                ("deadlocks", deadlocks),
                ("server_memory", 8.0e9 + t * 4.0e6 + wave(17.0, 1.0e8)),
            ]
        } else if mode == "oracle" {
            commits_o += (600.0 + wave(6.0, 220.0)) * 5.0;
            rollbacks_o += (4.0 + wave(8.0, 3.0)) * 5.0;
            executions += (5200.0 + wave(10.0, 1800.0)) * 5.0;
            logical += (80_000.0 + wave(5.0, 20_000.0)) * 5.0;
            physical_reads += (900.0 + wave(4.0, 500.0)) * 5.0;
            physical_writes += (300.0 + wave(7.0, 150.0)) * 5.0;
            redo += (900_000.0 + wave(9.0, 400_000.0)) * 5.0;
            parses += (700.0 + wave(11.0, 250.0)) * 5.0;
            hard += (12.0 + wave(13.0, 8.0)).max(0.0) * 5.0;
            vec![
                ("sess_active", (6.0 + wave(7.0, 3.0)).round()),
                ("sess_inactive", (31.0 + wave(11.0, 5.0)).round()),
                ("sess_blocked", (0.5 + wave(15.0, 1.5)).round().max(0.0)),
                ("user_commits", commits_o),
                ("user_rollbacks", rollbacks_o),
                ("executions", executions),
                ("logical_reads", logical),
                ("cache_hits", logical - physical_reads),
                ("physical_reads", physical_reads),
                ("physical_writes", physical_writes),
                ("redo_size", redo),
                ("parse_total", parses),
                ("parse_hard", hard),
            ]
        } else if gaps && (70..78).contains(&k) {
            // The server did not answer: nothing was read.
            Vec::new()
        } else {
            commits += (420.0 + wave(6.0, 160.0)) * 5.0;
            rollbacks += (3.0 + wave(8.0, 2.0)) * 5.0;
            returned += (9000.0 + wave(10.0, 4000.0)) * 5.0;
            fetched += (800.0 + wave(12.0, 300.0)) * 5.0;
            inserted += (60.0 + wave(7.0, 50.0)) * 5.0;
            updated += (35.0 + wave(9.0, 25.0)) * 5.0;
            deleted += (8.0 + wave(11.0, 6.0)) * 5.0;
            hit += (6000.0 + wave(5.0, 900.0)) * 5.0;
            read += (90.0 + wave(4.0, 50.0)) * 5.0;
            vec![
                ("sess_active", (4.0 + wave(7.0, 3.0)).round()),
                ("sess_idle", (12.0 + wave(11.0, 3.0)).round()),
                ("sess_idle_tx", (1.0 + wave(5.0, 1.0)).round().max(0.0)),
                ("longest_query", (3.0 + wave(9.0, 2.5)).max(0.1)),
                ("xact_commit", commits),
                ("xact_rollback", rollbacks),
                ("tup_returned", returned),
                ("tup_fetched", fetched),
                ("tup_inserted", inserted),
                ("tup_updated", updated),
                ("tup_deleted", deleted),
                ("blks_hit", hit),
                ("blks_read", read),
                ("db_size", 5.0e9 + t * 3.0e5),
                ("locks_waiting", (0.5 + wave(15.0, 1.5)).round().max(0.0)),
            ]
        };
        samples.push(Sample { raw: Raw { at, values }, top: Top::Keep, repl: Replication::Hidden });
    }
    samples
}

/// The fed history of a Db2 database: 180 readings five seconds apart, with waves so every card has a line to look at.
fn sweep_db2_dash_history() -> Vec<crate::app::dashboard::Sample> {
    use crate::app::dashboard::{Raw, Replication, Sample, Top};
    let (mut commits, mut rollbacks, mut read, mut returned, mut inserted, mut updated, mut deleted) = (1.0e6, 5.0e3, 1.0e8, 9.0e6, 1.0e6, 4.0e5, 1.0e5);
    let (mut waits, mut deadlocks, mut timeouts, mut overflows, mut logical, mut physical) = (300.0, 2.0, 5.0, 40.0, 5.0e9, 5.0e7);
    let mut samples = Vec::new();
    for k in 1..=180u32 {
        let (t, at) = (f64::from(k), f64::from(k) * 5.0);
        let wave = |period: f64, amp: f64| (t / period).sin() * amp;
        commits += (310.0 + wave(6.0, 120.0)) * 5.0;
        rollbacks += (2.0 + wave(8.0, 1.5)) * 5.0;
        read += (52000.0 + wave(10.0, 20000.0)) * 5.0;
        returned += (4000.0 + wave(12.0, 1500.0)) * 5.0;
        inserted += (60.0 + wave(7.0, 50.0)) * 5.0;
        updated += (35.0 + wave(9.0, 25.0)) * 5.0;
        deleted += (8.0 + wave(11.0, 6.0)) * 5.0;
        waits += (0.4 + wave(15.0, 0.4)).max(0.0) * 5.0;
        deadlocks += if k % 60 == 0 { 1.0 } else { 0.0 };
        timeouts += if k % 25 == 0 { 2.0 } else { 0.0 };
        overflows += (0.05 + wave(13.0, 0.04)).max(0.0) * 5.0;
        logical += (60000.0 + wave(5.0, 9000.0)) * 5.0;
        physical += (900.0 + wave(4.0, 500.0)) * 5.0;
        let values: Vec<(&'static str, f64)> = vec![
            ("conns", (38.0 + wave(13.0, 6.0)).round()),
            ("executing", (6.0 + wave(7.0, 4.0)).round().max(0.0)),
            ("commits", commits),
            ("rollbacks", rollbacks),
            ("rows_read", read),
            ("rows_returned", returned),
            ("rows_inserted", inserted),
            ("rows_updated", updated),
            ("rows_deleted", deleted),
            ("lock_waits", waits.floor()),
            ("deadlocks", deadlocks),
            ("lock_timeouts", timeouts),
            ("sort_overflows", overflows.floor()),
            ("pool_l_reads", logical),
            ("pool_p_reads", physical),
            ("bp_hit", logical - physical),
            ("log_used", 2.0e9 + t * 4.0e6 + wave(17.0, 1.0e8)),
            ("log_available", 6.0e9 - t * 4.0e6),
        ];
        samples.push(Sample { raw: Raw { at, values }, top: Top::Hidden, repl: Replication::Hidden });
    }
    samples
}

fn sweep_dash_top() -> Vec<crate::app::dashboard::TopQuery> {
    let row = |query: &str, calls: f64, total_ms: f64, rows: f64| crate::app::dashboard::TopQuery { query: query.into(), calls, total_ms, mean_ms: total_ms / calls, rows };
    vec![
        row("SELECT o.id, o.total FROM orders o JOIN customers c ON c.id = o.customer_id WHERE c.region = $1 AND o.status = $2 ORDER BY o.created_at DESC LIMIT $3", 48210.0, 912_340.5, 482_100.0),
        row("UPDATE accounts SET balance = balance - $1 WHERE id = $2", 9_120.0, 154_220.0, 9_120.0),
        row("SELECT count(*) FROM events WHERE created_at > now() - interval '1 hour'", 610.0, 98_000.0, 610.0),
        row("INSERT INTO audit_log (actor, action, payload) VALUES ($1, $2, $3)", 120_400.0, 61_300.0, 120_400.0),
    ]
}

/// A saved connection of `kind` that the fixture does not have (the sweep's SQL Server and Oracle): its id.
fn sweep_added_connection(this: &mut AppRoot, kind: ConnectionKind, uri: &str, cx: &mut Context<AppRoot>) -> String {
    let id = uuid::Uuid::new_v4();
    this.saved_connections.push(SavedConnection {
        id,
        name: if kind == ConnectionKind::Mssql { "Inventory SQL Server" } else { "Billing Oracle" }.into(),
        uri: uri.into(),
        kind,
        save_password: false,
        is_pinned: false,
        disabled: false,
        ssh_tunnel: false,
        preset: None,
    });
    cx.notify();
    id.to_string()
}

/// B-dashboard: the Server Dashboard on a server that has run for 15 minutes (`postgres`), with a stretch where it did not answer and the
/// message that goes with it (`gaps`), and the Redis one.
fn sweep_dashboard(c: &mut SweepCapture, mode: &str) -> Result<(), String> {
    use crate::app::dashboard::Top;
    let name = c.name.clone();
    SWEEP_DASH_NOW.store(0, std::sync::atomic::Ordering::Relaxed);
    c.with_app(|this, window, cx| {
        this.dashboard_injected = Some(Arc::new(crate::app::dashboard::Injected {
            make: Box::new(|| Box::new(SweepDash) as Box<dyn crate::app::dashboard::DashSession>),
            clock: Arc::new(|| f64::from(SWEEP_DASH_NOW.fetch_add(5, std::sync::atomic::Ordering::Relaxed))),
        }));
        let connection = match mode {
            "redis" => crate::ui_fixture::REDIS_ID.to_owned(),
            "mssql" => sweep_added_connection(this, ConnectionKind::Mssql, "sqlserver://monitor@sql01.example.com:1433/master", cx),
            "oracle" => sweep_added_connection(this, ConnectionKind::Oracle, "oracle://monitor@ora01.example.com:1521/FREEPDB1", cx),
            _ => crate::ui_fixture::POSTGRES_ID.to_owned(),
        };
        this.open_dashboard(&connection, window, cx);
        // The clock stops before it can tick: the fake time of the sweep must not read over the history that is fed in.
        let view = this.dashboards.values().next().cloned().expect("a Server Dashboard tab");
        view.update(cx, |view, _| view.stop_clock());
    });
    let view = c.with_app(|this, _, _| this.dashboards.values().next().cloned().expect("a Server Dashboard tab"));
    // The tab's own first reading comes from a worker thread: it is in before the history is (it is the oldest point).
    for _ in 0..500 {
        if c.cx.update(|app| view.read(app).snapshot().samples) >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        c.settle();
    }
    let mut history = sweep_dash_history(mode);
    if !matches!(mode, "redis" | "mssql" | "oracle") {
        if let Some(last) = history.last_mut() {
            last.top = Top::Rows(sweep_dash_top());
        }
    }
    for sample in history {
        c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.feed(sample, cx))).unwrap();
    }
    if mode == "gaps" {
        c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.feed_failure(905.0, "terminating connection due to administrator command".into(), cx))).unwrap();
    }
    for _ in 0..8 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// The Server Dashboard of a Db2 database that has run for 15 minutes.
fn sweep_db2_dashboard(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_db2(c);
    let name = c.name.clone();
    SWEEP_DASH_NOW.store(0, std::sync::atomic::Ordering::Relaxed);
    c.with_app(|this, window, cx| {
        this.dashboard_injected = Some(Arc::new(crate::app::dashboard::Injected {
            make: Box::new(|| Box::new(SweepDash) as Box<dyn crate::app::dashboard::DashSession>),
            clock: Arc::new(|| f64::from(SWEEP_DASH_NOW.fetch_add(5, std::sync::atomic::Ordering::Relaxed))),
        }));
        this.open_dashboard(crate::ui_fixture::POSTGRES_ID, window, cx);
        // The clock stops before it can tick: the fake time of the sweep must not read over the history that is fed in.
        let view = this.dashboards.values().next().cloned().expect("a Server Dashboard tab");
        view.update(cx, |view, _| view.stop_clock());
    });
    let view = c.with_app(|this, _, _| this.dashboards.values().next().cloned().expect("a Server Dashboard tab"));
    for _ in 0..500 {
        if c.cx.update(|app| view.read(app).snapshot().samples) >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        c.settle();
    }
    for sample in sweep_db2_dash_history() {
        c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.feed(sample, cx))).unwrap();
    }
    for _ in 0..8 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// What a replicated server answers a Server Dashboard in the sweep: a MongoDB replica set whose secondary is 18 s behind (and a third
/// member that is down), or a PostgreSQL primary with a standby that replays 12 s late and a slot nobody reads that holds 3 GB of WAL.
struct SweepRepl;

impl crate::app::dashboard::DashSession for SweepRepl {
    fn rows(&mut self, sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let row = |cells: &[&str]| -> Vec<Option<String>> { cells.iter().map(|cell| Some((*cell).to_owned())).collect() };
        if sql.contains("pg_is_in_recovery()::text") {
            return Ok(vec![row(&["170002", "false"])]);
        }
        if sql.contains("FROM pg_stat_replication") {
            return Ok(vec![
                row(&["10.0.4.21", "walreceiver", "streaming", "sync", "3/9A000148", "3/9A000148", "3/9A000148", "3/9A000148", "0.0004", "0.0011", "0.0019", "0"]),
                row(&["10.0.4.22", "standby-eu", "streaming", "async", "3/9A000148", "3/99F00000", "3/99E00000", "3/99D00000", "1.2", "6.8", "12.4", "23068672"]),
            ]);
        }
        if sql.contains("FROM pg_replication_slots") {
            return Ok(vec![row(&["standby_eu", "physical", "", "true", "reserved", "23068672"]), row(&["old_analytics", "logical", "warehouse", "false", "extended", "3435973836"])]);
        }
        crate::app::dashboard::DashSession::rows(&mut SweepDash, sql)
    }

    fn redis_info(&mut self) -> Result<String, crate::sql_account::catalog::ReadError> {
        crate::app::dashboard::DashSession::redis_info(&mut SweepDash)
    }

    fn server_status(&mut self) -> Result<serde_json::Value, crate::sql_account::catalog::ReadError> {
        let long = |n: f64| serde_json::json!({ "$numberLong": format!("{n:.0}") });
        Ok(serde_json::json!({
            "connections": { "current": 38, "available": 800, "active": 5 }, "mem": { "resident": 2400 },
            "network": { "bytesIn": long(5.0e8), "bytesOut": long(9.0e8) },
            "opcounters": { "insert": long(2.0e5), "query": long(1.0e6), "update": long(4.0e4), "delete": long(1.0e3), "getmore": long(3.0e3), "command": long(2.0e6) },
            "globalLock": { "activeClients": { "readers": 2, "writers": 1 } }, "ok": 1.0
        }))
    }

    fn mongo_command(&mut self, _: &str, command: serde_json::Value) -> Result<serde_json::Value, crate::sql_account::catalog::ReadError> {
        let date = |ms: i64| serde_json::json!({ "$date": { "$numberLong": ms.to_string() } });
        let member = |id: i32, name: &str, state: i32, state_str: &str, health: i32, applied: i64| {
            serde_json::json!({
                "_id": id, "name": name, "health": health, "state": state, "stateStr": state_str, "uptime": if health == 1 { 604_800 } else { 0 },
                "optimeDate": date(applied / 1000 * 1000), "lastAppliedWallTime": date(applied), "lastHeartbeatRecv": date(1_797_007_106_000_i64),
                "lastHeartbeatMessage": if health == 1 { "" } else { "Error connecting to rs-c.example.net:27017 :: caused by :: Connection refused" },
                "infoMessage": "", "syncSourceHost": if state == 2 { "rs-a.example.net:27017" } else { "" },
            })
        };
        let name = command.as_object().and_then(|object| object.keys().next().cloned()).unwrap_or_default();
        Ok(match name.as_str() {
            "replSetGetStatus" => serde_json::json!({
                "set": "orders-rs", "date": date(1_797_007_108_000_i64), "myState": 1, "ok": 1.0,
                "members": [
                    member(0, "rs-a.example.net:27017", 1, "PRIMARY", 1, 1_797_007_107_000),
                    member(1, "rs-b.example.net:27017", 2, "SECONDARY", 1, 1_797_007_089_000),
                    member(2, "rs-c.example.net:27017", 8, "(not reachable/healthy)", 0, 1_797_006_820_000),
                ],
            }),
            "find" => serde_json::json!({ "cursor": { "firstBatch": [{ "ts": { "$timestamp": { "t": 1_796_920_000, "i": 1 } } }], "id": 0, "ns": "local.oplog.rs" }, "ok": 1 }),
            "collStats" => serde_json::json!({ "size": 9_800_000_000_i64, "maxSize": 21_474_836_480_i64, "ok": 1 }),
            _ => serde_json::json!({ "ok": 1 }),
        })
    }
}

/// The fed history of a replica set: 180 readings five seconds apart, MongoDB's counters in waves.
fn sweep_mongo_dash_history() -> Vec<crate::app::dashboard::Sample> {
    use crate::app::dashboard::{Raw, Replication, Sample, Top};
    let (mut query, mut insert, mut update, mut command, mut bytes_in, mut bytes_out) = (1.0e6, 2.0e5, 4.0e4, 2.0e6, 5.0e8, 9.0e8);
    (1..=180u32)
        .map(|k| {
            let (t, at) = (f64::from(k), f64::from(k) * 5.0);
            let wave = |period: f64, amp: f64| (t / period).sin() * amp;
            query += (400.0 + wave(8.0, 150.0)) * 5.0;
            insert += (60.0 + wave(6.0, 25.0)) * 5.0;
            update += (30.0 + wave(9.0, 12.0)) * 5.0;
            command += (900.0 + wave(7.0, 300.0)) * 5.0;
            bytes_in += (4.0e5 + wave(10.0, 1.5e5)) * 5.0;
            bytes_out += (8.0e5 + wave(11.0, 3.0e5)) * 5.0;
            let values = vec![
                ("conn_current", (38.0 + wave(13.0, 6.0)).round()),
                ("conn_active", (5.0 + wave(7.0, 3.0)).round()),
                ("op_query", query),
                ("op_getmore", t * 40.0),
                ("op_insert", insert),
                ("op_update", update),
                ("op_delete", t * 3.0),
                ("op_command", command),
                ("net_in", bytes_in),
                ("net_out", bytes_out),
                ("mem_resident", 2.4e9 + wave(17.0, 3.0e7)),
                ("wt_cache_used", 3.1e9 + t * 2.0e6),
                ("wt_cache_max", 4.0e9),
                ("clients_readers", (2.0 + wave(9.0, 1.0)).round()),
                ("clients_writers", (1.0 + wave(5.0, 1.0)).round().max(0.0)),
                ("doc_returned", query * 3.0),
                ("doc_inserted", insert),
                ("doc_updated", update),
                ("doc_deleted", t * 3.0),
            ];
            Sample { raw: Raw { at, values }, top: Top::Hidden, repl: Replication::Hidden }
        })
        .collect()
}

/// The Replication section of the Server Dashboard on a replica set with a member behind and one down (`mongo`), and on a PostgreSQL
/// primary with a standby that replays late and a slot that holds a lot of WAL back. The tab's own first reading is the section; the 15
/// minutes of history behind it, with a lag that grows and falls, are fed in.
fn sweep_dashboard_replication(c: &mut SweepCapture, mongo: bool) -> Result<(), String> {
    use crate::app::dashboard::{Replication, Status, Top};
    let name = c.name.clone();
    SWEEP_DASH_NOW.store(0, std::sync::atomic::Ordering::Relaxed);
    c.with_app(|this, window, cx| {
        this.dashboard_injected = Some(Arc::new(crate::app::dashboard::Injected {
            make: Box::new(|| Box::new(SweepRepl) as Box<dyn crate::app::dashboard::DashSession>),
            clock: Arc::new(|| f64::from(SWEEP_DASH_NOW.fetch_add(5, std::sync::atomic::Ordering::Relaxed))),
        }));
        this.open_dashboard(if mongo { crate::ui_fixture::MONGO_ID } else { crate::ui_fixture::POSTGRES_ID }, window, cx);
        let view = this.dashboards.values().next().cloned().expect("a Server Dashboard tab");
        view.update(cx, |view, _| view.stop_clock());
    });
    let view = c.with_app(|this, _, _| this.dashboards.values().next().cloned().expect("a Server Dashboard tab"));
    for _ in 0..500 {
        if c.cx.update(|app| view.read(app).snapshot().samples) >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        c.settle();
    }
    // What the server said of its replication, as the real reading parsed it: the last point of the history carries it.
    let section = c.cx.update(|app| view.read(app).snapshot().replication);
    let mut history = if mongo { sweep_mongo_dash_history() } else { sweep_dash_history("postgres") };
    let last = history.len() - 1;
    // The lag is a few hundred milliseconds for the first 100 readings, then climbs to what the section reads now. The card and the header
    // of the capture are one number: the card is drawn from the very `lag` of each reading's section.
    let end = section.lag().unwrap_or(0.0);
    for (at, sample) in history.iter_mut().enumerate() {
        let lag = if at < 100 { 0.3 + (at as f64 / 5.0).sin().abs() * 0.4 } else { 0.3 + (end - 0.3) * (at - 99) as f64 / (last - 99) as f64 };
        sample.repl = if at == last { section.clone() } else { Replication::Status(Status { lag: Some(lag), ..Status::default() }) };
        if !mongo && at == last {
            sample.top = Top::Hidden;
        }
    }
    for sample in history {
        c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.feed(sample, cx))).unwrap();
    }
    for _ in 0..8 {
        c.settle();
    }
    // The section is below the charts: scroll the cards to their end (the layout has run) so the whole section is in the capture.
    c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.scroll_to_end_for_capture(cx))).unwrap();
    for _ in 0..8 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// B5: a SQL file tab with edits of its own whose file changed on disk (`changed`) or went away (`missing`): the banner above the editor.
fn sweep_file_changed(c: &mut SweepCapture, missing: bool) -> Result<(), String> {
    let name = c.name.clone();
    let dir = std::env::temp_dir().join(format!("tablex-sweep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let path = dir.join("monthly_report.sql");
    std::fs::write(&path, "SELECT id, name, status\nFROM orders\nWHERE status = 'pending'\nORDER BY id;\n").map_err(|error| error.to_string())?;
    let opened = path.clone();
    c.with_app(|this, window, cx| this.open_sql_path(opened, window, cx));
    for _ in 0..6 {
        c.settle();
    }
    let stamp = crate::sql_file::stamp(&path).map_err(|error| error.to_string())?;
    let change = if missing {
        crate::app::file_changed::FileChange::Missing
    } else {
        crate::app::file_changed::FileChange::Changed { disk: Arc::from("SELECT id, name\nFROM orders\nWHERE status = 'paid';\n"), stamp }
    };
    c.with_app(|this, _, cx| {
        let tab_id = this.active_id();
        this.file_changes.banners.insert(tab_id, change);
        cx.notify();
    });
    for _ in 0..4 {
        c.settle();
    }
    let shot = c.shot(&name, c.handle);
    let _ = std::fs::remove_dir_all(&dir);
    shot
}

// ---- team projects (see `app/project`) -----------------------------------------------------------------------------------

/// The temporary folder of a sweep project, its Git repositories and its remote; removed when dropped.
struct SweepProjectDir(std::path::PathBuf);

impl Drop for SweepProjectDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `git args` in `dir`, on no user or system configuration (nothing of the user's is read or written).
fn sweep_git(dir: &std::path::Path, args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .map_err(|error| format!("git {args:?}: {error}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr))) }
}

fn sweep_write(dir: &std::path::Path, relative: &str, text: &str) -> Result<(), String> {
    let path = dir.join(relative);
    std::fs::create_dir_all(path.parent().ok_or("no parent")?).map_err(|error| error.to_string())?;
    std::fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))
}

/// How a sweep project is made.
#[derive(Clone, Copy, PartialEq)]
enum SweepProjectKind {
    /// In a repository with a bare remote: one commit ahead, one behind, four changed files.
    Git,
    /// A folder of a newer format (`format = 2`), in no repository.
    Newer,
    /// A small folder in no repository (what the Welcome page lists as a recent project).
    Small,
}

/// A project named `name` in a new temporary folder: connections (one with `${VAR}`s, one that is not TOML), queries
/// in sub-folders, and for `Git` a repository with its remote and a teammate's commit waiting. Returns the folder
/// of the project, canonical (the app keys a project by it).
fn sweep_project_folder(name: &str, kind: SweepProjectKind) -> Result<(SweepProjectDir, std::path::PathBuf), String> {
    use engine_connect::project as pf;
    let base = std::fs::canonicalize(std::env::temp_dir()).map_err(|error| error.to_string())?.join(format!("tablex-sweep-project-{}", uuid::Uuid::new_v4()));
    let guard = SweepProjectDir(base.clone());
    let (remote, mine, theirs) = (base.join("remote.git"), base.join("mine"), base.join("theirs"));
    let project = if kind == SweepProjectKind::Git { mine.join("shop") } else { base.join(name) };
    std::fs::create_dir_all(&project).map_err(|error| error.to_string())?;
    pf::create(&project, name).map_err(|error| error.to_string())?;
    if kind == SweepProjectKind::Newer {
        sweep_write(&project, pf::MANIFEST_FILE, &format!("name = \"{name}\"\nformat = 2\nlayout = \"v2\"\n"))?;
    }
    if kind == SweepProjectKind::Small {
        sweep_write(&project, "connections/ledger.toml", "name = \"Ledger\"\ntype = \"sqlite\"\npath = \"ledger.db\"\n")?;
        sweep_write(&project, "queries/month-end.sql", "select 1;\n")?;
    } else {
        sweep_write(&project, "connections/orders.toml", "name = \"Orders\"\ntype = \"postgresql\"\nhost = \"db.example.com\"\nport = 5432\ndatabase = \"orders\"\nuser = \"app\"\n\n[ssh]\nenabled = true\nhost = \"bastion.example.com\"\nuser = \"deploy\"\n")?;
        sweep_write(&project, "connections/reports.toml", "name = \"Reports\"\ntype = \"sqlite\"\npath = \"reports.db\"\ncolor = \"#E5484D\"\nproduction = true\n")?;
        sweep_write(&project, "connections/staging.toml", "name = \"Staging\"\ntype = \"postgresql\"\nhost = \"${SWEEP_STAGING_HOST}\"\nport = \"${SWEEP_STAGING_PORT:-5432}\"\ndatabase = \"orders\"\nuser = \"${SWEEP_STAGING_USER:-app}\"\n")?;
        sweep_write(&project, "connections/broken.toml", "name = \"Legacy\"\ntype = [unclosed\n")?;
        for (path, text) in [
            ("queries/daily.sql", "-- tablex: connection=reports\nselect count(*) from orders;\n"),
            ("queries/loose.sql", "select 2;\n"),
            ("queries/analytics/funnel.sql", "select 3;\n"),
            ("queries/reports/weekly.sql", "-- tablex: connection=reports\nselect date_trunc('week', created_at) as week, sum(total)\nfrom orders\ngroup by 1\norder by 1;\n"),
            ("queries/reports/monthly/q1.sql", "select 4;\n"),
        ] {
            sweep_write(&project, path, text)?;
        }
    }
    if kind == SweepProjectKind::Git {
        std::fs::create_dir_all(&remote).map_err(|error| error.to_string())?;
        sweep_git(&remote, &["init", "--bare", "-b", "main"])?;
        sweep_git(&mine, &["init", "-b", "main"])?;
        let configure = |dir: &std::path::Path, who: &str| -> Result<(), String> {
            sweep_git(dir, &["config", "user.name", who])?;
            sweep_git(dir, &["config", "user.email", "sweep@example.invalid"])?;
            sweep_git(dir, &["config", "commit.gpgsign", "false"])
        };
        configure(&mine, "Sweep")?;
        sweep_git(&mine, &["remote", "add", "origin", remote.to_str().ok_or("path")?])?;
        sweep_git(&mine, &["add", "-A"])?;
        sweep_git(&mine, &["commit", "-m", "first"])?;
        sweep_git(&mine, &["push", "-u", "origin", "main"])?;
        sweep_git(&base, &["clone", remote.to_str().ok_or("path")?, "theirs"])?;
        configure(&theirs, "Mate")?;
        sweep_write(&theirs, "shop/queries/support/tickets.sql", "select 5;\n")?;
        sweep_git(&theirs, &["add", "-A"])?;
        sweep_git(&theirs, &["commit", "-m", "add the support query"])?;
        sweep_git(&theirs, &["push"])?;
        // One commit of mine, not pushed; then the teammate's is fetched (one behind); then edits not committed.
        sweep_write(&project, "queries/loose.sql", "select 22;\n")?;
        sweep_git(&mine, &["commit", "-am", "tune the loose query"])?;
        sweep_git(&mine, &["fetch"])?;
        sweep_write(&project, "queries/daily.sql", "-- tablex: connection=reports\nselect count(*), sum(total) from orders;\n")?;
        sweep_write(&project, "queries/reports/quarterly.sql", "select 6;\n")?;
        sweep_write(&project, "connections/billing.toml", "name = \"Billing\"\ntype = \"postgresql\"\nhost = \"billing.example.com\"\ndatabase = \"billing\"\nuser = \"app\"\n")?;
        std::fs::remove_file(project.join("queries/analytics/funnel.sql")).map_err(|error| error.to_string())?;
    }
    let project = std::fs::canonicalize(&project).map_err(|error| error.to_string())?;
    Ok((guard, project))
}

impl SweepCapture {
    /// Waits (for real: the scan runs on a thread) until every open project has been read, its Git state too when it has one.
    fn project_scanned(&mut self, git: bool) {
        for _ in 0..80 {
            self.settle();
            if self.with_app(|this, _, _| this.projects.idle() && this.projects.open.iter().all(|open| !git || open.git.is_some())) {
                break;
            }
        }
        self.settle();
    }

    /// Opens the project at `root` (trusting it first when `trusted`) and waits for its scan.
    fn project_open(&mut self, root: &std::path::Path, trusted: bool, git: bool) {
        self.with_app(|this, _, cx| {
            if trusted {
                this.trust_project(root, cx);
            }
            this.open_project_at(root.to_owned(), cx);
        });
        self.project_scanned(git);
    }

    /// The app on a project state file of its own (in the temporary data dir), nothing remembered.
    fn project_fresh_state(&mut self) {
        let state = test_data::private_file("projects.json");
        self.with_app(|this, _, _| this.projects = project::ProjectUi::for_test(state));
        self.settle();
    }

    /// A right click on the row `id` of the tree, which opens its menu.
    fn right_click_row(&mut self, id: &NavigatorNodeId) {
        let y = sweep_row_y(self, id);
        self.mouse(SWEEP_TREE_X, y, gpui::MouseButton::Right);
    }
}

fn sweep_project(c: &mut SweepCapture, case: &str) -> Result<(), String> {
    use SweepProjectKind::{Git, Newer, Small};
    if std::process::Command::new("git").arg("--version").output().is_err() {
        return Err("no git on the PATH".into());
    }
    let name = c.name.clone();
    c.project_fresh_state();
    let header = |root: &std::path::Path| NavigatorNodeId::ProjectSection { project: root.to_string_lossy().into_owned() };
    match case {
        "trusted" | "header-menu" | "commit" | "commit-many" | "connection-menu" | "project-connection-menu" | "query-tab" | "connect-error" => {
            let (_dir, root) = sweep_project_folder("Shop", Git)?;
            c.project_open(&root, true, true);
            let key = root.to_string_lossy().into_owned();
            match case {
                "trusted" => c.shot(&name, c.handle),
                "header-menu" => {
                    c.right_click_row(&header(&root));
                    c.shot(&name, c.handle)
                }
                "commit" | "commit-many" => {
                    if case == "commit-many" {
                        for n in 1..=14 {
                            sweep_write(&root, &format!("queries/reports/report-{n:02}.sql"), "select 1;\n")?;
                        }
                    }
                    c.with_app(|this, _, cx| this.open_commit_dialog(&key, cx));
                    c.project_scanned(true);
                    c.shot(&format!("{name}-empty"), c.handle)?;
                    c.type_text("tune the daily query, add the quarterly one");
                    c.shot(&name, c.handle)
                }
                "connection-menu" => {
                    // Right click on a connection of the app (not the project's): Add to Project with the open project.
                    c.right_click_row(&NavigatorNodeId::Connection { connection: crate::ui_fixture::POSTGRES_ID.into() });
                    let downs = std::env::var("TABLEX_SWEEP_DOWNS").ok().and_then(|value| value.parse().ok()).unwrap_or(23);
                    for _ in 0..downs {
                        c.key("down");
                    }
                    c.key("right");
                    c.shot(&name, c.handle)
                }
                "project-connection-menu" => {
                    let orders = c.with_app(|this, _, _| this.saved_connections.iter().find(|saved| saved.name == "Orders").map(|saved| saved.id.to_string())).ok_or("no Orders")?;
                    c.right_click_row(&NavigatorNodeId::Connection { connection: orders });
                    c.shot(&name, c.handle)
                }
                "query-tab" => {
                    c.with_app(|this, _, cx| this.open_project_query(&key, "queries/reports/weekly.sql", None, cx));
                    for _ in 0..4 {
                        c.settle();
                    }
                    c.shot_all(&name)
                }
                _ => {
                    // Connecting a connection whose file names a variable that is not set (no fixture service: the real gate runs).
                    let staging = c.with_app(|this, _, _| this.saved_connections.iter().find(|saved| saved.name == "Staging").map(|saved| saved.id.to_string())).ok_or("no Staging")?;
                    c.with_app(|this, _, cx| {
                        this.scenario_ui.service = None;
                        this.ensure_connected(staging.clone(), None, cx);
                    });
                    c.settle();
                    c.shot_all(&name)
                }
            }
        }
        "untrusted" => {
            // Opening a folder nobody trusted asks first; "Not Now" leaves it open with its tunnel off.
            let (_dir, root) = sweep_project_folder("Shop", Git)?;
            c.project_open(&root, false, true);
            c.shot(&format!("{name}-dialog"), c.handle)?;
            c.key("escape");
            c.shot(&name, c.handle)
        }
        "untrusted-menu" => {
            let (_dir, root) = sweep_project_folder("Shop", Git)?;
            c.project_open(&root, false, true);
            c.key("escape");
            c.right_click_row(&header(&root));
            c.shot(&name, c.handle)
        }
        "read-only" => {
            let (_dir, root) = sweep_project_folder("Roadmap", Newer)?;
            c.project_open(&root, true, false);
            c.shot(&name, c.handle)?;
            c.right_click_row(&header(&root));
            c.shot(&format!("{name}-menu"), c.handle)
        }
        "welcome" => {
            // Two projects opened and closed again are the recent ones; a third is open.
            let (_first, ledger) = sweep_project_folder("Ledger", Small)?;
            let (_second, billing) = sweep_project_folder("Billing", Small)?;
            let (_third, shop) = sweep_project_folder("Shop", Git)?;
            for root in [&ledger, &billing] {
                c.project_open(root, true, false);
                c.with_app(|this, _, cx| this.close_project(&root.to_string_lossy(), cx));
                c.settle();
            }
            c.project_open(&shop, true, true);
            c.shot(&name, c.handle)
        }
        other => Err(format!("unknown project case {other}")),
    }
}

/// Column Profile on the fixture's `orders`, seeded (no server): `whole` the table read whole with a number selected (its histogram);
/// `sample` a sample with a text selected (its most frequent values); `reading` a profile still reading, with the Cancel button;
/// `date` a date selected; `failed` a column that could not be read, selected.
fn sweep_profile(c: &mut SweepCapture, case: &str) -> Result<(), String> {
    use crate::app::profile::model::{self, ColumnProfile, Scope};
    use crate::app::profile::sql::Kind;
    let name = c.name.clone();
    let column = |name: &str, data_type: &str, kind: Kind, rows: u64, non_null: u64, distinct: u64| ColumnProfile { rows, non_null, distinct: Some(distinct), ..ColumnProfile::new(name, data_type, kind) };
    let top = |values: &[(&str, u64)]| values.iter().map(|(value, count)| ((*value).to_owned(), *count)).collect::<Vec<_>>();
    let rows = if case == "sample" { 100_000 } else { 48_213 };
    let mut id = column("id", "bigint", Kind::Number, rows, rows, rows);
    (id.min, id.max, id.avg, id.median) = (Some("1".into()), Some(rows.to_string()), Some(format!("{}", rows / 2)), Some(format!("{}", rows / 2)));
    let mut customer = column("customer", "character varying(120)", Kind::Text, rows, rows - 38, rows / 9);
    (customer.min, customer.max) = (Some("Abbott Freight".into()), Some("Zenith Supply Co.".into()));
    (customer.len_min, customer.len_max, customer.len_avg) = (Some(4), Some(61), Some(17.4));
    customer.top = top(&[("Harbor Lane Traders", 1204), ("Northwind Retail", 987), ("Pacific Acme Ltd", 902), ("Blue Spruce Foods", 744), ("Orchard & Vine", 690), ("Summit Outfitters", 655), ("Kestrel Logistics", 601), ("Redwood Hardware", 512), ("Lumen Optics", 498), ("Granite Works", 430)]);
    let mut status = column("status", "text", Kind::Text, rows, rows, 5);
    (status.min, status.max) = (Some("cancelled".into()), Some("shipped".into()));
    (status.len_min, status.len_max, status.len_avg) = (Some(4), Some(9), Some(6.3));
    status.top = top(&[("shipped", 31_204), ("paid", 9_870), ("pending", 5_122), ("cancelled", 1_433), ("refunded", 584)]);
    let mut total = column("total", "numeric(12,2)", Kind::Number, rows, rows - 412, 9_377);
    (total.min, total.max, total.avg, total.median) = (Some("0.99".into()), Some("12480.00".into()), Some("184.3127".into()), Some("96.50".into()));
    total.top = top(&[("19.99", 1544), ("49.00", 1210), ("9.99", 1042), ("99.00", 880), ("149.00", 702), ("24.50", 640), ("59.90", 611), ("199.00", 540), ("29.99", 502), ("79.00", 477)]);
    let mut quantity = column("quantity", "integer", Kind::Number, rows, rows, 18);
    (quantity.min, quantity.max, quantity.avg, quantity.median) = (Some("1".into()), Some("24".into()), Some("2.7412".into()), Some("2".into()));
    quantity.top = top(&[("1", 20_100), ("2", 12_040), ("3", 6_400), ("4", 3_020), ("5", 1_990)]);
    let mut created = column("created_at", "timestamp without time zone", Kind::Date, rows, rows, rows - 120);
    (created.min, created.max, created.avg, created.median) = (Some("2021-03-04 09:12:44".into()), Some("2024-11-28 17:03:09".into()), Some("2023-02-19 11:48:31".into()), Some("2023-03-02 06:20:15".into()));
    let mut shipped = column("shipped", "boolean", Kind::Boolean, rows, rows - 3_911, 2);
    shipped.top = top(&[("true", 31_204), ("false", 13_098)]);
    let mut note = column("note", "text", Kind::Text, rows, 6_210, 5_804);
    (note.min, note.max) = (Some("Call before delivery".into()), Some("Wrap as a gift".into()));
    (note.len_min, note.len_max, note.len_avg) = (Some(3), Some(840), Some(52.9));
    note.top = top(&[("Leave at the door", 402), ("Call before delivery", 311), ("", 12)]);
    let payload = column("payload", "bytea", Kind::Opaque, rows, rows - 40_100, 0);
    let mut discount = ColumnProfile::new("discount", "numeric(5,2)", Kind::Number);
    discount.error = Some("canceling statement due to statement timeout".into());
    let mut columns: Vec<(String, String, Option<ColumnProfile>)> = [id, customer, status, total, quantity, created, shipped, note, payload, discount].into_iter().map(|profile| (profile.name.clone(), profile.data_type.clone(), Some(profile))).collect();
    let (selected, histogram) = match case {
        "sample" => (2, None),
        "date" => (5, {
            let plan = model::bucket_plan(1_614_849_164.0, 1_732_813_389.0, false).unwrap();
            let heights = [12u64, 40, 90, 160, 310, 420, 640, 880, 1210, 1450, 1900, 2210, 2480, 2300, 2100, 1700, 1280, 900, 560, 210];
            Some(model::histogram(Kind::Date, false, plan, &heights.iter().enumerate().map(|(at, count)| (at as f64, *count * 2)).collect::<Vec<_>>()))
        }),
        "failed" => (9, None),
        _ => (3, {
            let plan = model::bucket_plan(0.99, 12480.0, false).unwrap();
            let heights = [21_400u64, 11_200, 6_300, 3_100, 1_800, 1_100, 800, 520, 380, 240, 160, 110, 80, 60, 40, 22, 14, 9, 5, 3];
            Some(model::histogram(Kind::Number, false, plan, &heights.iter().enumerate().map(|(at, count)| (at as f64, *count)).collect::<Vec<_>>()))
        }),
    };
    let reading = case == "reading";
    if reading {
        columns.iter_mut().skip(4).for_each(|(_, _, profile)| *profile = None);
    }
    let scope = if case == "sample" { Scope { total: None, estimate: Some(12_480_000), sample: Some(100_000), approximate: false, percent: Some(1.0) } } else { Scope { total: Some(48_213), estimate: Some(48_213), sample: None, approximate: false, percent: None } };
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        let target = crate::app::profile::ProfileTarget { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), table: "orders".into(), kind: ConnectionKind::Postgres, is_table: true };
        let view = this.create_profile_tab(target, None, cx);
        view.update(cx, |view, cx| view.seed(columns, scope, selected, histogram, reading, cx));
    });
    for _ in 0..3 {
        c.settle();
    }
    c.shot_all(&name)
}

/// B7: the Generate Test Data wizard on the fixture's `orders`, at the step `step` (`columns`, `settings`, `run`); `production`: on a
/// connection of a production type.
fn sweep_mock_data(c: &mut SweepCapture, step: &str, production: bool) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        if production {
            let profile = crate::settings::connection::ConnectionProfile { type_id: crate::settings::connection::PRODUCTION.into(), ..Default::default() };
            this.connection_policy.set_profile(crate::ui_fixture::POSTGRES_ID, profile);
        }
        let origin = crate::app::structure_edit::apply::TableOrigin {
            connection: crate::ui_fixture::POSTGRES_ID.into(),
            database: "warehouse".into(),
            schema: "public".into(),
            object: "orders".into(),
        };
        this.open_mock_data(origin, window, cx);
    });
    for _ in 0..8 {
        c.settle();
    }
    let view = c.with_app(|this, _, _| this.mock_datas.values().next().cloned().expect("a Generate Test Data tab"));
    let steps = match step {
        "columns" => 0,
        "settings" => 1,
        _ => 2,
    };
    for _ in 0..steps {
        c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.next(window, cx))).unwrap();
        for _ in 0..4 {
            c.settle();
        }
    }
    c.shot(&name, c.handle)
}

/// Build Query on the Postgres fixture with tables of a made-up shop: `empty` (a schema's menu: no table yet), `joins` (three tables
/// and the line of a join picked), `grid` (aggregates, a filter, a sort and a LEFT join), `results` (the same after Run) and
/// `self-join` (one table twice: the second box has an alias).
fn sweep_query_builder(c: &mut SweepCapture, stage: &str) -> Result<(), String> {
    use crate::app::query_builder::model::{fixtures, Aggregate, JoinKind, SortDir};
    use crate::app::results::diagram::model::TableRef;
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        let namespace = crate::app::data_transfer::Namespace { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into() };
        this.open_query_builder(namespace, None, window, cx);
    });
    for _ in 0..4 {
        c.settle();
    }
    let view = c.with_app(|this, _, _| this.query_builders.values().next().cloned().expect("a Query Builder tab"));
    let table = |name: &str| TableRef { database: "warehouse".into(), schema: Some("public".into()), table: name.into() };
    let customers = fixtures::properties(&["id", "name", "city"], &[]);
    let orders = fixtures::properties(&["id", "customer_id", "total", "status"], &[(&["customer_id"], "public.customers", &["id"])]);
    let items = fixtures::properties(&["id", "order_id", "sku", "qty"], &[(&["order_id"], "public.orders", &["id"])]);
    let staff = fixtures::properties(&["id", "name", "boss_id"], &[(&["boss_id"], "public.staff", &["id"])]);
    let tables: Vec<(&str, Arc<crate::catalog::TableProperties>)> = match stage {
        "empty" => Vec::new(),
        "self-join" => vec![("staff", staff.clone()), ("staff", staff)],
        _ => vec![("orders", orders), ("customers", customers), ("items", items)],
    };
    let ticks: &[(usize, &str)] = match stage {
        "self-join" => &[(0, "name"), (1, "name")],
        "empty" => &[],
        _ => &[(1, "name"), (0, "status"), (0, "total"), (2, "qty")],
    };
    c.cx.update_window(c.handle, |_, _, app| {
        view.update(app, |view, cx| {
            for (name, properties) in tables {
                view.place_for_test(table(name), properties, cx);
            }
            for (at, column) in ticks {
                view.tick_for_test(*at, column, cx);
            }
            if matches!(stage, "joins" | "grid" | "results") {
                view.join_for_test(0, None, cx);
            }
            if stage == "self-join" {
                view.edit_row_for_test(1, |row| row.alias = "boss".into(), cx);
            }
            if matches!(stage, "grid" | "results") {
                // name, status, SUM(total) > 100, COUNT(DISTINCT qty); orders LEFT JOIN customers; sorted by name.
                view.join_for_test(0, Some(JoinKind::Left), cx);
                view.edit_row_for_test(1, |row| row.filter = "<> 'internal'".into(), cx);
                view.edit_row_for_test(2, |row| {
                    row.aggregate = Aggregate::Sum;
                    row.alias = "spent".into();
                    row.filter = "> 100".into();
                }, cx);
                view.edit_row_for_test(3, |row| row.aggregate = Aggregate::CountDistinct, cx);
                view.sort_for_test(0, SortDir::Asc, cx);
                view.sort_for_test(2, SortDir::Desc, cx);
            }
        })
    })
    .map_err(|error| error.to_string())?;
    c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.show_rows_for_test(window, cx))).map_err(|error| error.to_string())?;
    for _ in 0..8 {
        c.settle();
    }
    if stage == "results" {
        // Run puts the rows in the tab's grid; the capture puts a few there the way the import preview does.
        let tab = c.with_app(|this, _, _| this.workspace.active_tab().map(|tab| tab.id).expect("the builder tab"));
        c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.mark_ran_for_test(cx))).map_err(|error| error.to_string())?;
        c.with_app(|this, _, cx| {
            let rows = [("ann", "415", "9"), ("bea", "280", "5"), ("cy", "190", "4"), ("dee", "150", "7")];
            let columns = ["name".to_owned(), "spent".to_owned(), "COUNT(DISTINCT qty)".to_owned()];
            this.show_text_preview(tab, &columns, &["text".into(), "numeric".into(), "bigint".into()], rows.len(), |row, column| Some([rows[row].0, rows[row].1, rows[row].2][column].to_owned()), cx);
        });
        for _ in 0..8 {
            c.settle();
        }
    }
    c.shot(&name, c.handle)
}

/// B8: the backup and restore wizard on the Mongo fixture's first database, with fake `mongodump` / `mongorestore` that only
/// answer `--version`. `step`: `source`, `settings`, `restore` (the flags of a restore of an archive) or `summary` (a restore that ended).
fn sweep_mongo_backup(c: &mut SweepCapture, step: &str) -> Result<(), String> {
    use crate::app::backup::Mode;
    use crate::backup::job::{Operation, Outcome, Report};
    use crate::backup::process::{RunState, Stream};
    use std::os::unix::fs::PermissionsExt as _;
    let name = c.name.clone();
    let dir = std::env::temp_dir().join(format!("tablex-sweep-backup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    for (tool, version) in [("mongodump", "mongodump version: 100.9.4"), ("mongorestore", "mongorestore version: 100.9.4")] {
        let path = dir.join(tool);
        std::fs::write(&path, format!("#!/bin/sh\necho '{version}'\n")).map_err(|error| error.to_string())?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).map_err(|error| error.to_string())?;
    }
    let archive = dir.join("fixture_db_0-20261202.archive.gz");
    std::fs::write(&archive, [0x6d, 0xe2, 0x99, 0x81, 0, 0, 0, 0]).map_err(|error| error.to_string())?;
    let mongo = crate::ui_fixture::MONGO_ID;
    let (dump, restore) = (dir.join("mongodump").display().to_string(), dir.join("mongorestore").display().to_string());
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        let mut settings = (**this.settings).clone();
        settings.query.mongodump_path = dump;
        settings.query.mongorestore_path = restore;
        *this.settings = Arc::new(settings);
        this.driver_runtime.session_uris.insert(mongo.into(), engine_connect::records::RuntimeUri::new("mongodb://ann@127.0.0.1:27017/fixture_db_0".to_owned()));
        cx.notify();
    });
    c.settle();
    let target = crate::app::data_transfer::Namespace { connection: mongo.into(), database: "fixture_db_0".into(), schema: String::new() };
    let restoring = matches!(step, "restore" | "summary");
    let init = crate::app::backup::BackupInit {
        mode: if restoring { Mode::Restore } else { Mode::Backup },
        target,
        tables: Vec::new(),
        archive: restoring.then(|| archive.clone()),
    };
    c.with_app(|this, window, cx| this.open_backup(init, window, cx));
    for _ in 0..6 {
        c.settle();
    }
    let wizard = c.with_app(|this, _, _| this.backups.values().next().cloned().expect("the wizard"));
    if step != "source" {
        c.cx.update_window(c.handle, |_, window, app| wizard.update(app, |view, cx| view.next(window, cx))).unwrap();
        for _ in 0..4 {
            c.settle();
        }
    }
    if step == "summary" {
        let state = RunState::new();
        state.push(Stream::Err, "2026-12-02T10:01:00.000+0000\trestoring fixture_db_0.orders from archive");
        state.push(Stream::Err, "2026-12-02T10:01:05.000+0000\t10 document(s) restored successfully. 0 document(s) failed to restore.");
        let report = Report {
            operation: Operation::Restore,
            outcome: Outcome::Completed,
            tool: Some("mongorestore 100.9.4".into()),
            command: Some("mongorestore --uri=<hidden> --gzip --archive=fixture_db_0-20261202.archive.gz".into()),
            output: None,
            documents: Some((10, 0)),
            bytes: 0,
            elapsed: Duration::from_secs_f64(5.2),
            errors: Vec::new(),
            leftover: None,
            via: None,
        };
        c.cx.update_window(c.handle, |_, _, app| wizard.update(app, |view, cx| view.seed_report(report, state, cx))).unwrap();
        for _ in 0..4 {
            c.settle();
        }
    }
    let shot = c.shot(&name, c.handle);
    let _ = std::fs::remove_dir_all(&dir);
    shot
}

/// A schema with a few tables and views for the data dictionary dialog.
struct SweepDictionaryReader;

impl crate::app::schema_compare::SchemaReader for SweepDictionaryReader {
    fn list(&mut self) -> Result<Vec<(String, bool)>, String> {
        Ok(["accounts", "customers", "order_lines", "orders", "recent_orders"].iter().map(|name| ((*name).to_owned(), *name == "recent_orders")).collect())
    }

    fn describe(&mut self, name: &str) -> Result<Option<engine_driver_api::sql::TableProperties>, String> {
        let column = |name: &str, data_type: &str, primary_key: bool| engine_driver_api::sql::TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..Default::default() };
        Ok(Some(engine_driver_api::sql::TableProperties { columns: vec![column("id", "bigint", true), column(&format!("{name}_name"), "text", false)], ..Default::default() }))
    }
}

/// A MongoDB database for the data dictionary dialog.
struct SweepDictionaryMongo;

impl crate::app::data_dictionary::MongoSource for SweepDictionaryMongo {
    fn collections(&mut self) -> Result<Vec<String>, String> {
        Ok(["customers", "events", "orders", "sessions"].iter().map(|name| (*name).to_owned()).collect())
    }

    fn validator(&mut self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn sample(&mut self, _: &str, size: u32, _: &std::sync::atomic::AtomicBool) -> Result<crate::mongo_sample::Sample, String> {
        Ok(crate::mongo_sample::Sample { documents: size as usize, fields: vec![crate::mongo_sample::SampledField { path: "_id".into(), types: vec!["objectId"], percent: 100 }] })
    }

    fn indexes(&mut self, _: &str) -> Result<Vec<crate::mongo_admin::MongoIndexInfo>, String> {
        Ok(Vec::new())
    }
}

/// B9: the Export Data Dictionary dialog on the Postgres fixture's `public` schema (`sql`), or on the Mongo fixture's first database
/// (`mongo`, which also samples documents).
fn sweep_data_dictionary(c: &mut SweepCapture, mongo: bool) -> Result<(), String> {
    use crate::app::data_dictionary::Scope;
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        this.seed_connection_tree_scenario();
        this.schema_compare_injected = Some(Arc::new(|_: &crate::app::data_transfer::Namespace| -> Box<dyn crate::app::schema_compare::SchemaReader> { Box::new(SweepDictionaryReader) })
            as Arc<crate::app::schema_compare::InjectedReader>);
        this.data_dictionary_mongo_injected = Some(Arc::new(|| -> Box<dyn crate::app::data_dictionary::MongoSource> { Box::new(SweepDictionaryMongo) })
            as Arc<crate::app::data_dictionary::InjectedMongo>);
        let scope = if mongo {
            let id = NavigatorNodeId::Database { connection: crate::ui_fixture::MONGO_ID.into(), database: "fixture_db_0".into() };
            Scope::Mongo { id, connection: crate::ui_fixture::MONGO_ID.into(), database: "fixture_db_0".into() }
        } else {
            Scope::Sql(crate::app::data_transfer::Namespace { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into() })
        };
        this.open_data_dictionary(scope, window, cx);
    });
    for _ in 0..10 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// B10: three SSH profiles in the app database (the test binary's own temporary one), stored before the app opens so the connection
/// dialog's Tunnel tab offers them.
fn sweep_store_ssh_profiles() -> Result<(), String> {
    use crate::ssh_tunnel::{SshAuthMethod, SshSettings};
    use engine_connect::tunnel::profile::{self, SshProfile};
    let db = engine_storage::app_db::default_path();
    for (index, (name, host, user, port)) in [("Production bastion", "bastion.example.com", "deploy", 22), ("Staging jump host", "jump.staging.example.com", "ops", 2222), ("Office gateway", "gw.office.example.com", "ann", 22)].into_iter().enumerate() {
        let route = SshSettings { enabled: true, host: host.into(), port: port.to_string(), user: user.into(), auth: SshAuthMethod::Agent, ..SshSettings::default() };
        let made = SshProfile::new(format!("sweep-profile-{index}"), name.into(), &route, 1.0 + index as f64);
        profile::save(&db, &made)?;
    }
    Ok(())
}

/// B10: the Settings page of SSH profiles.
fn sweep_ssh_profiles_page(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        this.open_settings(window, cx);
        this.settings_go_to_page(crate::app::settings_view::Page::SshProfiles, cx);
    });
    for _ in 0..4 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// B10: the Tunnel tab with a stored profile picked in the profile select (`open`: the select left open on the list).
fn sweep_ssh_profile_picked(c: &mut SweepCapture, open: bool) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.mouse(685.0, 282.0, gpui::MouseButton::Left);
    if open {
        return c.shot(&name, c.handle);
    }
    c.key("down");
    c.key("down");
    c.key("enter");
    c.shot(&name, c.handle)
}

fn sweep_mongo_view_switch(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.shot(&format!("{name}-table"), c.handle)?;
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.set_mongo_view(tab, crate::mongo_result::MongoResultView::Document, cx);
    });
    c.settle();
    c.shot(&format!("{name}-json"), c.handle)?;
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.toggle_mongo_document_view(tab, cx);
    });
    c.settle();
    c.shot(&format!("{name}-tree"), c.handle)
}

/// The MongoDB query builder open on a find tab: an "all of" with a list rule and an "any of" group (a range, a nested path, an
/// array match with a rule of its own), the fields to show, two sort keys, a limit and the find they make. The fields and
/// their types are what a sample of the collection would have said.
fn sweep_mongo_query_builder(c: &mut SweepCapture) -> Result<(), String> {
    use crate::mongo_query::{MongoFieldCatalog, MongoSchemaState};
    use crate::mongo_result::{MongoFilterMode, MongoFilterRule, MongoFilterValueType};
    c.settle();
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        let mut sampler = crate::mongo_sample::Sampler::new();
        sampler.add(&bson::doc! {
            "_id": bson::oid::ObjectId::new(), "status": "paid", "total": 120.5, "created": bson::DateTime::now(),
            "customer": { "name": "Ada", "country": "VN" }, "tags": ["new", "gift"],
            "items": [ { "sku": "A-1", "qty": 2 }, { "sku": "B-7", "qty": 1 } ],
        });
        let Some(runtime) = this.workspace.runtime_mut(tab) else { return };
        let mongo = &mut runtime.mongo;
        mongo.schema = MongoSchemaState::Ready(std::sync::Arc::new(MongoFieldCatalog::from_sample(&sampler.finish())));
        mongo.filter_rules.clear();
        let status = mongo.add_filter_rule("status");
        let any = mongo.add_filter_group_in(0, true).expect("a group");
        let total = mongo.add_filter_rule_in(any, "total").expect("a rule");
        let country = mongo.add_filter_rule_in(any, "customer.country").expect("a rule");
        let items = mongo.add_filter_rule_in(any, "items").expect("a rule");
        let sku = mongo.add_filter_rule_in(items, "sku").expect("a rule");
        let patch = |mongo: &mut crate::mongo_result::MongoResultState, id: u64, mode: MongoFilterMode, value_type: MongoFilterValueType, value: &str| {
            let rule: &mut MongoFilterRule = mongo.filter_rule_mut(id).expect("the rule");
            (rule.mode, rule.value_type, rule.value) = (mode, value_type, value.to_owned());
        };
        patch(mongo, status, MongoFilterMode::In, MongoFilterValueType::Auto, "paid, shipped");
        patch(mongo, total, MongoFilterMode::GreaterThanOrEqual, MongoFilterValueType::Number, "100");
        patch(mongo, country, MongoFilterMode::Equals, MongoFilterValueType::Auto, "VN");
        patch(mongo, items, MongoFilterMode::ElemMatch, MongoFilterValueType::Auto, "");
        patch(mongo, sku, MongoFilterMode::StartsWith, MongoFilterValueType::Auto, "A-");
        let key = mongo.add_sort_key("total");
        mongo.sort_keys.iter_mut().find(|sort| sort.id == key).expect("the key").descending = true;
        mongo.add_sort_key("customer.name");
        mongo.add_projection_field("status");
        mongo.add_projection_field("total");
        mongo.add_projection_field("customer.name");
        mongo.skip_text = "20".into();
        mongo.limit_text = "100".into();
        mongo.filter_open = true;
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// Sets environment variables for one capture and puts them back after it, panic or not.
struct SweepEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl SweepEnv {
    fn set(seeds: &[(&'static str, &'static str)]) -> Self {
        Self(
            seeds
                .iter()
                .map(|(key, value)| {
                    let before = std::env::var_os(key);
                    std::env::set_var(key, value);
                    (*key, before)
                })
                .collect(),
        )
    }
}

impl Drop for SweepEnv {
    fn drop(&mut self) {
        for (key, before) in self.0.drain(..) {
            match before {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// The sweep's language (`TABLEX_SWEEP_LOCALE`: `en` by default, `vi` or `zh`). A fresh app applies the language of its settings
/// (English in tests), so each capture sets this again after the app is built.
fn sweep_locale() -> crate::i18n::Locale {
    match std::env::var("TABLEX_SWEEP_LOCALE").as_deref() {
        Ok("vi") => crate::i18n::Locale::Vi,
        Ok("zh") => crate::i18n::Locale::Zh,
        Ok("en") | Err(_) => crate::i18n::Locale::En,
        Ok(other) => panic!("TABLEX_SWEEP_LOCALE: unknown locale {other}"),
    }
}

fn sweep_list(name: &str, default: &str) -> Vec<String> {
    let raw = std::env::var(name).unwrap_or_else(|_| default.to_string());
    raw.split(',').map(|item| item.trim().to_string()).filter(|item| !item.is_empty()).collect()
}

fn sweep_panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into())
}

/// Renders one job in one theme and size in a fresh app; the stems of the PNGs it wrote.
fn sweep_run(
    job: &SweepJob,
    dir: &std::path::Path,
    (theme_name, mode): (&'static str, gpui_component::ThemeMode),
    size: (u32, u32),
    size_tag: &str,
) -> Result<Vec<String>, String> {
    let _env = SweepEnv::set(job.seeds);
    if job.name.starts_with("ssh-profile") {
        sweep_store_ssh_profiles()?;
    }
    let args = ["--ui-scenario", job.scenario, "--ui-fixture", job.fixture];
    // The narrow fixture is about the small window.
    let size = if job.fixture == "narrow" {
        UiScenario::from_args(["tablex-gpui", args[0], args[1], args[2], args[3]])?.map_or(size, |scenario| scenario.window_size())
    } else {
        size
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // The OS language of a Vietnamese sweep is Vietnamese, so the fresh app starts in it and what it writes while it
        // seeds its scenario (a toast, an error card, the labels the sidebar keeps) is Vietnamese too.
        crate::i18n::set_system_language(Some(sweep_locale().code()));
        let (cx, handle, app) = open_sweep_app(args, mode, size)?;
        crate::i18n::set(sweep_locale());
        let mut capture = SweepCapture {
            cx,
            handle,
            app,
            dir: dir.to_path_buf(),
            name: job.name.clone(),
            theme: theme_name,
            size_tag: size_tag.to_string(),
            files: Vec::new(),
        };
        // What the app does when the language is switched under open views (placeholders made in English).
        if crate::i18n::current() != crate::i18n::Locale::En {
            capture.with_app(|this, window, cx| this.settings_language_changed(window, cx));
        }
        capture.settle();
        // The Updates scenarios open their dialog on an 800 ms timer (after the 600 ms the first settle moves the clock).
        if job.scenario.starts_with("updates") {
            capture.settle();
        }
        match job.script {
            Some(script) => script(&mut capture)?,
            None => {
                let name = capture.name.clone();
                capture.shot_all(&name)?
            }
        }
        Ok::<_, String>(capture.files)
    }));
    match outcome {
        Ok(result) => result,
        Err(payload) => Err(format!("panic: {}", sweep_panic_text(payload.as_ref()))),
    }
}

fn sweep_html_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn sweep_write_index(dir: &std::path::Path, files: &[String], problems: &[String], took: Duration) {
    let mut html = String::from(
        "<!doctype html><meta charset=utf-8><title>tablex UI sweep</title>\
         <style>body{font:13px -apple-system,sans-serif;margin:16px;background:#1b1b1d;color:#ddd}\
         .grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(460px,1fr));gap:14px}\
         figure{margin:0}img{width:100%;border:1px solid #444;display:block}figcaption{padding:3px 0;font-family:monospace}\
         .bad{color:#f88}a{color:inherit}</style>",
    );
    html += &format!("<h2>{} images in {:.0}s</h2>", files.len(), took.as_secs_f32());
    if !problems.is_empty() {
        html += "<h3 class=bad>Not rendered</h3><ul class=bad>";
        for problem in problems {
            html += &format!("<li>{}</li>", sweep_html_escape(problem));
        }
        html += "</ul>";
    }
    html += "<div class=grid>";
    let mut sorted = files.to_vec();
    sorted.sort();
    for stem in sorted {
        html += &format!(
            "<figure><a href=\"{stem}.png\"><img loading=lazy src=\"{stem}-small.png\"></a><figcaption>{stem}</figcaption></figure>"
        );
    }
    html += "</div>";
    std::fs::write(dir.join("index.html"), html).expect("write index.html");
}

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_ui_sweep() {
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    assert!(dir.is_absolute(), "TABLEX_CAPTURE_DIR must be absolute");
    std::fs::create_dir_all(&dir).unwrap();
    let started = Instant::now();

    let filter = sweep_list("TABLEX_SWEEP_FILTER", "");
    let themes: Vec<(&'static str, gpui_component::ThemeMode)> = sweep_list("TABLEX_SWEEP_THEMES", "dark,light")
        .iter()
        .map(|name| match name.as_str() {
            "dark" => ("dark", gpui_component::ThemeMode::Dark),
            "light" => ("light", gpui_component::ThemeMode::Light),
            other => panic!("TABLEX_SWEEP_THEMES: unknown theme {other}"),
        })
        .collect();
    let sizes: Vec<(u32, u32)> = sweep_list("TABLEX_SWEEP_SIZES", "1360x860")
        .iter()
        .map(|size| {
            let (width, height) = size.split_once('x').unwrap_or_else(|| panic!("TABLEX_SWEEP_SIZES: bad size {size}"));
            (width.parse().expect("a width"), height.parse().expect("a height"))
        })
        .collect();
    let all_fixtures = std::env::var("TABLEX_SWEEP_FIXTURES").as_deref() == Ok("all");
    sweep_locale();

    let mut jobs: Vec<SweepJob> = Vec::new();
    for kind in crate::ui_scenario::ScenarioKind::ALL {
        let name = kind.name();
        jobs.push(SweepJob { name: name.into(), scenario: name, fixture: "sample", seeds: &[], script: None, required: true });
        if all_fixtures && !kind.uses_showcase_data() {
            for fixture in ["populated", "pending-edits", "empty", "loading", "error", "narrow", "disconnected", "states"] {
                jobs.push(SweepJob { name: format!("{name}-{fixture}"), scenario: name, fixture, seeds: &[], script: None, required: false });
            }
        }
    }
    for (name, scenario, seeds) in SWEEP_SEEDS {
        jobs.push(SweepJob { name: (*name).into(), scenario, fixture: "sample", seeds, script: sweep_seed_script(name), required: true });
    }
    for (name, scenario, fixture, script) in SWEEP_SCRIPTS {
        jobs.push(SweepJob { name: (*name).into(), scenario, fixture, seeds: &[], script: Some(*script), required: true });
    }
    jobs.retain(|job| filter.is_empty() || filter.iter().any(|wanted| job.name.contains(wanted.as_str())));

    let (mut files, mut failures, mut warnings) = (Vec::new(), Vec::new(), Vec::new());
    // `summary.txt`: one line per job with the PNGs it wrote, so reviewers can split the work.
    let mut summary = String::new();
    for job in &jobs {
        let mut job_files: Vec<String> = Vec::new();
        let mut job_errors: Vec<String> = Vec::new();
        for theme in &themes {
            for size in &sizes {
                let size_tag = if sizes.len() > 1 { format!("-{}x{}", size.0, size.1) } else { String::new() };
                let began = Instant::now();
                match sweep_run(job, &dir, *theme, *size, &size_tag) {
                    Ok(written) => {
                        eprintln!("ok   {} {} {}x{} ({:.1}s, {} png)", job.name, theme.0, size.0, size.1, began.elapsed().as_secs_f32(), written.len());
                        job_files.extend(written.iter().cloned());
                        files.extend(written);
                    }
                    Err(error) => {
                        let line = format!("{} {} {}x{}: {error}", job.name, theme.0, size.0, size.1);
                        eprintln!("FAIL {line}");
                        job_errors.push(format!("{} {}x{}: {error}", theme.0, size.0, size.1));
                        if job.required { failures.push(line) } else { warnings.push(line) }
                    }
                }
            }
        }
        summary += &format!("{}: {}\n", job.name, job_files.iter().map(|stem| format!("{stem}.png")).collect::<Vec<_>>().join(" "));
        for error in job_errors {
            summary += &format!("  not rendered, {error}\n");
        }
    }
    std::fs::write(dir.join("summary.txt"), summary).expect("write summary.txt");
    let problems: Vec<String> = failures.iter().cloned().chain(warnings.iter().map(|line| format!("(fixture) {line}"))).collect();
    sweep_write_index(&dir, &files, &problems, started.elapsed());
    eprintln!(
        "ui-sweep: {} jobs, {} png, {} failed, {} fixture warnings, {:.0}s -> {}",
        jobs.len(),
        files.len() * 2,
        failures.len(),
        warnings.len(),
        started.elapsed().as_secs_f32(),
        dir.join("index.html").display()
    );
    assert!(failures.is_empty(), "render errors:\n{}", failures.join("\n"));
}

/// The time zone work: the cell details' conversion with its controls, a column's format dialog, and the
/// connection dialog's session zone (Advanced) and zone override (Overrides).
fn sweep_time_zone(c: &mut SweepCapture, what: &str) -> Result<(), String> {
    use crate::time_zone::{Pattern, TimeFormat, Zone};
    c.settle();
    let name = c.name.clone();
    match what {
        "convert" => {
            let found = c.with_app(|this, window, cx| {
                let tab = this.active_id();
                if let Some(runtime) = this.workspace.runtime_mut(tab) {
                    runtime.cell_detail.right_width = 300.0;
                }
                this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
                this.set_cell_detail_placement(tab, CellDetailPlacement::Right, cx);
                let position = (0..24).find_map(|column| {
                    let position = crate::grid::CellPosition { row: 0, column };
                    this.select_grid_cell(tab, position);
                    this.refresh_cell_detail(tab);
                    this.selected_cell_detail(tab)
                        .filter(|detail| crate::cell_value::convert_options(&detail.value).contains(&crate::cell_value::ConvertKind::TimeZone))
                        .map(|_| position)
                })?;
                let format = TimeFormat { target: Zone::Named("Asia/Ho_Chi_Minh".into()), pattern: Pattern::DateTimeZone, ..TimeFormat::default() };
                let form = crate::app::time_format_form::TimeFormatForm::new(&format, window, cx);
                let view = this.view_mut(tab);
                view.detail_ui.time = Some(form);
                view.detail_ui.convert.insert(position.column, crate::cell_value::ConvertKind::TimeZone);
                cx.notify();
                Some(position)
            });
            if found.is_none() {
                return Err("no cell the time zone conversion applies to in the first row".into());
            }
        }
        "grid" => {
            // "Show date-times in" set: the moved date columns name their zone in the header, and the
            // value pane shows a moved cell as the grid does.
            c.with_app(|this, _, cx| {
                let mut settings = (**this.settings).clone();
                settings.results.datetime_zone = "Asia/Tokyo".into();
                this.apply_settings(settings, None, cx);
                let tab = this.active_id();
                if let Some(runtime) = this.workspace.runtime_mut(tab) {
                    runtime.cell_detail.right_width = 300.0;
                }
                this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
                this.set_cell_detail_placement(tab, CellDetailPlacement::Right, cx);
                let moved = this.view(tab).grid_ui.zone_marks.as_ref().and_then(|marks| marks.iter().position(Option::is_some));
                if let Some(column) = moved {
                    this.select_grid_cell(tab, crate::grid::CellPosition { row: 0, column });
                    this.refresh_cell_detail(tab);
                }
            });
        }
        _ => {
            c.with_app(|this, window, cx| {
                let key = crate::app::column_time::ColumnKey { database: "shop".into(), schema: "public".into(), table: "orders".into(), column: "created_at".into() };
                this.show_column_time_dialog(
                    "sweep".into(),
                    key,
                    crate::app::column_time::TimeMenu::Integer,
                    Some("1752033379".into()),
                    Some(TimeFormat { target: Zone::Named("Asia/Ho_Chi_Minh".into()), pattern: Pattern::DateTimeOffset, ..TimeFormat::default() }),
                    window,
                    cx,
                );
            });
        }
    }
    c.settle();
    c.shot_all(&name)
}

fn sweep_time_zone_connection(c: &mut SweepCapture, tab: crate::connection_dialog::ConfigTab) -> Result<(), String> {
    let inputs = c
        .with_app(|this, _, _| this.connection_ui.last_inputs.clone())
        .ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.show_time_zone_for_capture(tab, window, cx));
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}


// ---- 0.1.18: the SQL editor's tools, snippets, diagnostics, "View as", timing, comments, charts, Redis, export ----

/// Where the clicks of these jobs land (points of the 1360 x 860 window; the headless window cannot say where an element is).
const V018_VIEW_AS_BUTTON: (f32, f32) = (1221.0, 473.0);
const V018_SORT_BUTTON_NAME: (f32, f32) = (645.0, 157.0);
const V018_FILTER_BUTTON: (f32, f32) = (333.0, 127.0);
const V018_FILTER_COLUMN: (f32, f32) = (435.0, 213.0);
const V018_FOOTER_SUMMARY: (f32, f32) = (300.0, 826.0);
const V018_EXPORT_BUTTON: (f32, f32) = (1222.0, 799.0);
const V018_REDIS_DOWNLOAD: (f32, f32) = (1052.0, 127.0);
/// The first character of the editor's first line, and the size of a character and of a line.
/// How far the Results page is wheeled to bring its Copy and export group in view.
const V018_SETTINGS_SCROLL: f32 = 1200.0;
const V018_EDITOR_TEXT: (f32, f32, f32, f32) = (315.0, 157.0, 8.0, 20.0);

/// A window of the sweep's own that shows one menu: the stand-in for a native menu (macOS draws its own, which no offscreen
/// render reaches), made from the same rows with the drawn menu the other platforms use.
struct SweepMenuView(gpui::Entity<gpui_component::menu::PopupMenu>);

impl gpui::Render for SweepMenuView {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::{ParentElement as _, Styled as _};
        gpui::div().size_full().bg(theme::background()).p(gpui::px(16.0)).child(gpui::div().w(gpui::px(260.0)).child(self.0.clone()))
    }
}

fn sweep_popup(rows: Vec<crate::app::assistant::MenuRow>, window: &mut gpui::Window, cx: &mut gpui::App) -> gpui::Entity<gpui_component::menu::PopupMenu> {
    use gpui_component::menu::{PopupMenu, PopupMenuItem};
    PopupMenu::build(window, cx, move |menu, window, cx| {
        rows.into_iter().fold(menu, |menu, row| match row.action {
            Some(action) => menu.item(PopupMenuItem::new(crate::app::assistant::menu_label(row.label)).action(action).disabled(row.disabled)),
            None if !row.submenu.is_empty() => {
                let submenu = sweep_popup(row.submenu, window, cx);
                menu.item(PopupMenuItem::submenu(crate::app::assistant::menu_label(row.label), submenu).disabled(row.disabled))
            }
            None => menu.separator(),
        })
    })
}

/// A key pressed in `window` (not the app's own).
fn sweep_key_in(c: &mut SweepCapture, window: gpui::AnyWindowHandle, key: &str) {
    let os = c.cx.update(|app| app.platform_info().os);
    let keystroke = gpui::Keystroke::parse_with_os(key, os).expect("a keystroke");
    c.cx.update_window(window, |_, window, app| window.dispatch_keystroke(keystroke, app)).unwrap();
    c.settle();
}

/// The SQL editor's right-click menu, as the drawn menu shows its rows; with `text`, walked down to Text and into it.
fn sweep_v018_editor_menu(c: &mut SweepCapture, text: bool) -> Result<(), String> {
    use gpui::Focusable as _;
    c.settle();
    let rows = crate::app::assistant::editor_menu_rows(
        crate::app::assistant::Editing { cut: true, copy: true, paste: true },
        crate::app::assistant::EditorAsks { explain: true, fix: true },
    );
    let window = c
        .cx
        .open_window(gpui::size(gpui::px(760.0), gpui::px(560.0)), |window, cx| {
            let menu = sweep_popup(rows, window, cx);
            menu.focus_handle(cx).focus(window, cx);
            let view = cx.new(|_| SweepMenuView(menu));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .map_err(|error| format!("the window does not open: {error}"))?;
    let window: gpui::AnyWindowHandle = window.into();
    c.settle();
    if text {
        // Cut, Copy, Paste, Select All, Format SQL, Text.
        for _ in 0..6 {
            sweep_key_in(c, window, "down");
        }
        sweep_key_in(c, window, "right");
    }
    let name = c.name.clone();
    c.shot(&name, window)
}

// ---- v0.1.19: the aggregation builder -------------------------------------------------------------------

const V019_PIPELINE: &str = "[{ $match: { active: true } }, { $project: { name: 1, count: 1 } }, { $sort: { count: -1 } }]";

/// An Aggregate tab on the sweep's MongoDB connection with a three-stage pipeline in Stages mode, in a window `width` wide.
fn sweep_v019_aggregate(c: &mut SweepCapture, width: f32) -> u64 {
    c.cx
        .update_window(c.handle, |_, window, app| {
            window.resize(gpui::size(gpui::px(width), gpui::px(1000.0)));
            window.bounds_changed(app);
        })
        .expect("the window is open");
    let tab = c.with_app(|this, _, cx| {
        let draft = crate::aggregate::AggregateDraft::restore(
            V019_PIPELINE,
            crate::aggregate::AggregateOptions::default(),
            crate::aggregate::EditorMode::Stages,
            true,
            None,
            None,
        );
        this.open_aggregate_tab(crate::ui_fixture::MONGO_ID, "fixture_db_0", "fixture_collection_00", draft, cx)
    });
    c.settle();
    c.settle();
    tab
}

fn sweep_v019_stage_id(c: &mut SweepCapture, tab: u64, index: usize) -> u64 {
    c.with_app(|this, _, _| this.aggregate_draft(tab).map(|draft| draft.stages[index].id)).expect("the stage")
}

/// Every card with its editor on the left and the documents of its output on the right.
fn sweep_v019_stages_wide(c: &mut SweepCapture) -> Result<(), String> {
    sweep_v019_aggregate(c, 1900.0);
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The three-stage pipeline with the stage outputs shown as `view` (list, json, table) in `place` (auto, below, right,
/// window) in a window `width` wide, tall enough for every card. The window of the outputs is captured too.
fn sweep_v021_stage_output(c: &mut SweepCapture, width: f32, view: &str, place: &str) -> Result<(), String> {
    use crate::app::aggregate::stage_output::StagePlace;
    use crate::app::aggregate::view::AggregateResultView;
    let tab = sweep_v019_aggregate(c, width);
    c.cx
        .update_window(c.handle, |_, window, app| {
            window.resize(gpui::size(gpui::px(width), gpui::px(1500.0)));
            window.bounds_changed(app);
        })
        .expect("the window is open");
    let second = sweep_v019_stage_id(c, tab, 1);
    let view = match view {
        "json" => AggregateResultView::Json,
        "table" => AggregateResultView::Table,
        _ => AggregateResultView::List,
    };
    let place = match place {
        "below" => StagePlace::Below,
        "right" => StagePlace::Right,
        "window" => StagePlace::Window,
        _ => StagePlace::Auto,
    };
    c.with_app(|this, _, cx| {
        for id in this.aggregate_draft(tab).map(|draft| draft.stages.iter().map(|stage| stage.id).collect::<Vec<_>>()).unwrap_or_default() {
            this.set_stage_view(tab, id, view, cx);
        }
        this.select_stage_output(tab, second, cx);
        this.set_stage_place(tab, place, cx);
    });
    c.settle();
    c.settle();
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// One stage full size: its input, its editor and its output.
fn sweep_v019_focus(c: &mut SweepCapture) -> Result<(), String> {
    let tab = sweep_v019_aggregate(c, 1900.0);
    let second = sweep_v019_stage_id(c, tab, 1);
    c.with_app(|this, _, cx| this.aggregate_focus_stage(tab, Some(second), cx));
    c.settle();
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The completion menu of the last stage's editor: the fields the `$project` before it gives, then the operators.
fn sweep_v019_completion(c: &mut SweepCapture) -> Result<(), String> {
    let tab = sweep_v019_aggregate(c, 1500.0);
    let last = sweep_v019_stage_id(c, tab, 2);
    c.with_app(|this, window, cx| {
        if let Some(body) = this.aggregate_ui.tab(tab).and_then(|ui| ui.stages.get(&last)).map(|editors| editors.body.clone()) {
            body.update(cx, |state, cx| state.focus(window, cx));
        }
    });
    c.key("cmd-a");
    c.type_text("{ ");
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The "..." menu of a stage, drawn as the real menu draws it, over the cards.
fn sweep_v019_stage_menu(c: &mut SweepCapture) -> Result<(), String> {
    use gpui::Focusable as _;
    let tab = sweep_v019_aggregate(c, 1500.0);
    let second = sweep_v019_stage_id(c, tab, 1);
    let name = c.name.clone();
    c.shot(&format!("{name}-cards"), c.handle)?;
    let root = c.app.downgrade();
    let window = c
        .cx
        .open_window(gpui::size(gpui::px(520.0), gpui::px(360.0)), |window, cx| {
            let menu = gpui_component::menu::PopupMenu::build(window, cx, move |menu, _, _| {
                crate::app::aggregate::view::stage_menu(menu, root, tab, second, true)
            });
            menu.focus_handle(cx).focus(window, cx);
            let view = cx.new(|_| SweepMenuView(menu));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .map_err(|error| format!("the window does not open: {error}"))?;
    let window: gpui::AnyWindowHandle = window.into();
    c.settle();
    c.shot(&name, window)
}

/// Text mode with the results right of the editor: the one output pane on its Preview side, or (`run`) on the
/// Results side with the JSON view of the first document. Also with the window narrowed to the pane's minimum.
fn sweep_aggregate_text(c: &mut SweepCapture, run: bool) -> Result<(), String> {
    let tab = c.with_app(|this, _, cx| {
        let draft = crate::aggregate::AggregateDraft::restore(
            V019_PIPELINE,
            crate::aggregate::AggregateOptions::default(),
            crate::aggregate::EditorMode::Text,
            true,
            None,
            None,
        );
        let tab = this.open_aggregate_tab(crate::ui_fixture::MONGO_ID, "fixture_db_0", "fixture_collection_00", draft, cx);
        this.set_results_place(tab, crate::app::results::placement::ResultsPlace::Right, cx);
        tab
    });
    c.settle();
    c.settle();
    if run {
        c.with_app(|this, window, cx| this.run_aggregate(tab, window, cx));
        c.settle();
        c.with_app(|this, _, cx| {
            this.set_aggregate_result_view(tab, crate::app::aggregate::view::AggregateResultView::Json, cx)
        });
    }
    c.settle();
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)?;
    c.cx
        .update_window(c.handle, |_, window, app| {
            window.resize(gpui::size(gpui::px(860.0), gpui::px(800.0)));
            window.bounds_changed(app);
        })
        .expect("the window is open");
    c.settle();
    c.settle();
    c.shot(&format!("{name}-narrow"), c.handle)
}

/// An Aggregate tab whose connection is gone: the samples it has stay under a banner; a pipeline without one (opened
/// after the disconnect) has the card with Reconnect. Each wide and narrow.
fn sweep_aggregate_lost(c: &mut SweepCapture, mode: crate::aggregate::EditorMode) -> Result<(), String> {
    let open = |c: &mut SweepCapture, pipeline: &str| {
        let tab = c.with_app(|this, _, cx| {
            let options = crate::aggregate::AggregateOptions::default();
            let draft = crate::aggregate::AggregateDraft::restore(pipeline, options, mode, true, None, None);
            let tab = this.open_aggregate_tab(crate::ui_fixture::MONGO_ID, "fixture_db_0", "fixture_collection_00", draft, cx);
            this.set_results_place(tab, crate::app::results::placement::ResultsPlace::Right, cx);
            tab
        });
        c.settle();
        c.settle();
        tab
    };
    let resize = |c: &mut SweepCapture, width: f32| {
        c.cx
            .update_window(c.handle, |_, window, app| {
                window.resize(gpui::size(gpui::px(width), gpui::px(900.0)));
                window.bounds_changed(app);
            })
            .expect("the window is open");
        c.settle();
        c.settle();
    };
    open(c, V019_PIPELINE);
    c.with_app(|this, _, cx| {
        let mongo = crate::ui_fixture::MONGO_ID;
        let epoch = this.sessions.begin_connect(mongo).expect("not connected yet");
        this.sessions.finish_connect(mongo, epoch, Ok(()));
        this.disconnect_connection(mongo, cx);
        assert!(this.sessions.was_dropped(mongo));
    });
    c.settle();
    let name = c.name.clone();
    for width in [1500.0, 860.0] {
        resize(c, width);
        c.shot(&format!("{name}-sample-{width}"), c.handle)?;
    }
    open(c, "[{ $match: { active: false } }, { $limit: 5 }]");
    for width in [1500.0, 860.0] {
        resize(c, width);
        c.shot(&format!("{name}-bare-{width}"), c.handle)?;
    }
    Ok(())
}

/// A script that is one aggregate call: the toolbar offers "Open in Aggregation Builder".
fn sweep_v019_script_open_in_aggregate(c: &mut SweepCapture) -> Result<(), String> {
    c.cx
        .update_window(c.handle, |_, window, app| {
            window.resize(gpui::size(gpui::px(1500.0), gpui::px(900.0)));
            window.bounds_changed(app);
        })
        .expect("the window is open");
    c.with_app(|this, window, cx| {
        this.open_mongo_script_tab(crate::ui_fixture::MONGO_ID, "fixture_db_0", "fixture_collection_00");
        let tab = this.active_id();
        let text = "// the active ones, most first\ndb.fixture_collection_00.aggregate([\n  { $match: { active: true } },\n  { $sort: { count: -1 } }\n])";
        this.set_script_text(tab, text.into(), window, cx);
        this.note_script_edit(tab);
    });
    c.settle();
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A snippet source of the sweep: what a project's `snippets/` folder brings.
struct SweepSnippets;

impl crate::snippets::SnippetSource for SweepSnippets {
    fn name(&self) -> String {
        "shop project".into()
    }

    fn read(&self) -> Vec<crate::snippets::Snippet> {
        vec![crate::snippets::Snippet {
            id: String::new(),
            name: "Active orders".into(),
            prefix: "actord".into(),
            body: "select * from orders where status = 'active' limit ${1:10};".into(),
            origin: crate::snippets::Origin::Source("shop project".into()),
        }]
    }
}

/// The user's snippets and the project's, in memory only (never the user's file).
fn sweep_v018_set_snippets(this: &mut AppRoot, cx: &mut gpui::Context<AppRoot>) -> Result<(), String> {
    use crate::snippets::Snippet;
    this.snippets = snippets_ui::SnippetsUi::new(None);
    this.save_user_snippet(Snippet::new("Count rows", "cnt", "select count(*) from $0;"), cx)?;
    this.save_user_snippet(Snippet::new("Top ten of a table", "top10", "select *\nfrom ${1:table_name}\norder by ${2:id} desc\nlimit 10;"), cx)?;
    this.save_user_snippet(Snippet::new("Rows per status", "perstatus", "select status, count(*) as n\nfrom orders\ngroup by status\norder by n desc;"), cx)?;
    this.add_snippet_source(Arc::new(SweepSnippets), cx);
    Ok(())
}

/// Settings > Snippets with three user snippets and one of a project (read only); with `dialog`, the edit dialog over it.
fn sweep_v018_snippets(c: &mut SweepCapture, dialog: bool) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| {
        sweep_v018_set_snippets(this, cx)?;
        this.open_snippets_manager(window, cx);
        if dialog {
            let existing = this.snippets.user.iter().find(|snippet| snippet.prefix == "top10").cloned();
            this.open_snippet_dialog(existing, String::new(), window, cx);
        }
        Ok::<_, String>(())
    })?;
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A query tab on the fixture's PostgreSQL `public` schema, its tables loaded, the editor focused.
fn sweep_v018_query_editor(c: &mut SweepCapture) -> Result<gpui::Entity<EditorState>, String> {
    c.settle();
    let opened = c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        let schema = NavigatorNodeId::Schema { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into() };
        let opened = this.open_new_query_for_node(&schema, cx);
        for group in [ObjectGroup::Tables, ObjectGroup::Views, ObjectGroup::MaterializedViews] {
            let id = navigator::object_group_id(crate::ui_fixture::POSTGRES_ID, "warehouse", "public", group);
            if this.navigator.loaded_children(&id).is_some() {
                continue;
            }
            if let Some(request) = this.navigator.toggle_expansion(&id).request {
                if let Some(generation) = this.navigator.load_generation(&request) {
                    this.navigator.apply_load(&request, generation, Ok(Vec::new()));
                }
            }
        }
        // The columns of `orders`, as the sidebar and the completion have them once it is open.
        let orders = NavigatorNodeId::Object { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() };
        this.apply_scenario_expansion(&orders);
        if let Some(folder) = orders.table_folder(crate::navigator::TableFolder::Columns) {
            this.apply_scenario_expansion(&folder);
        }
        this.navigator.toggle_expansion(&orders);
        opened
    });
    if !opened {
        return Err("no query tab opened on the fixture schema".into());
    }
    c.settle();
    c.with_app(|this, window, cx| {
        let tab = this.workspace.active_tab()?.id;
        let editor = this.query_editors.by_tab.get(&tab)?.clone();
        editor.update(cx, |state, cx| state.focus(window, cx));
        Some(editor)
    })
    .ok_or_else(|| "the query tab has no editor".into())
}

/// The completion list with a snippet in it (its prefix typed), then one of the project's.
fn sweep_v018_completion(c: &mut SweepCapture) -> Result<(), String> {
    let _editor = sweep_v018_query_editor(c)?;
    c.with_app(|this, _, cx| sweep_v018_set_snippets(this, cx))?;
    c.type_text("cn");
    let name = c.name.clone();
    c.shot(&name, c.handle)?;
    c.key("escape");
    c.key("cmd-a");
    c.type_text("act");
    c.shot(&format!("{name}-project"), c.handle)
}

fn sweep_hover_at(c: &mut SweepCapture, (x, y): (f32, f32)) -> Result<(), String> {
    let at = gpui::point(gpui::px(x), gpui::px(y));
    c.cx.update_window(c.handle, |_, window, app| {
        window.dispatch_event(gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent { position: at, pressed_button: None, modifiers: Default::default() }), app);
    })
    .map_err(|error| error.to_string())?;
    c.settle();
    c.settle();
    Ok(())
}

/// The squiggle of an unknown column (or table), then the pointer on it for the tooltip.
fn sweep_v018_unknown(c: &mut SweepCapture, column: bool) -> Result<(), String> {
    let _editor = sweep_v018_query_editor(c)?;
    let (text, word_at) = if column {
        ("select o.stauts, o.id, nme from orders o where flag = 1", "select o.".len())
    } else {
        ("select * from orders_x", "select * from ".len())
    };
    c.type_text(text);
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)?;
    let (x, y, width, _) = V018_EDITOR_TEXT;
    sweep_hover_at(c, (x + width * (word_at as f32 + 2.0), y))?;
    c.shot(&format!("{name}-hover"), c.handle)
}

/// Format SQL on a text it cannot format: the caret at the error, the underline, the message with line and column.
fn sweep_v018_format_error(c: &mut SweepCapture) -> Result<(), String> {
    let editor = sweep_v018_query_editor(c)?;
    c.with_app(|_, window, cx| {
        editor.update(cx, |state, cx| {
            state.set_value("select a,\n  b from t\nwhere name = 'abc", window, cx);
            state.set_selected_range(0..0, cx);
            state.focus(window, cx);
        })
    });
    c.settle();
    c.with_app(|this, window, cx| this.format_sql(window, cx));
    for _ in 0..3 {
        c.settle();
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)?;
    let (x, y, width, line) = V018_EDITOR_TEXT;
    sweep_hover_at(c, (x + width * 17.0, y + line * 2.0))?;
    c.shot(&format!("{name}-hover"), c.handle)
}

/// A page of text values of the kinds "View as" converts: a Unix timestamp, a JSON text, a Base64 picture.
fn sweep_v018_view_as_batch() -> arrow_array::RecordBatch {
    use base64::Engine as _;
    let mut picture = image::RgbaImage::new(120, 80);
    for (x, y, pixel) in picture.enumerate_pixels_mut() {
        *pixel = image::Rgba([(x * 2) as u8, (y * 3) as u8, 160, 255]);
    }
    let mut png = std::io::Cursor::new(Vec::new());
    picture.write_to(&mut png, image::ImageFormat::Png).expect("a PNG");
    let picture = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
    let column = |values: [&str; 3]| Arc::new(arrow_array::StringArray::from(values.iter().map(|value| Some((*value).to_owned())).collect::<Vec<_>>())) as arrow_array::ArrayRef;
    let schema = Arc::new(arrow_schema::Schema::new(
        ["created_ms", "payload", "avatar"].iter().map(|name| arrow_schema::Field::new(*name, arrow_schema::DataType::Utf8, true)).collect::<Vec<_>>(),
    ));
    arrow_array::RecordBatch::try_new(
        schema,
        vec![
            column(["1752033379687", "1752033380000", "plain"]),
            column([r#"{"id":42,"name":"Ada","tags":["a","b"],"active":true}"#, r#"{"id":43}"#, "plain"]),
            column([&picture, "plain", "plain"]),
        ],
    )
    .expect("a valid batch")
}

/// The Value panel on a value that "View as" converts: the menu open, then the conversion chosen.
fn sweep_v018_view_as(c: &mut SweepCapture, column: usize, kind: Option<crate::cell_value::ConvertKind>) -> Result<(), String> {
    c.settle();
    c.with_app(|this, _, cx| {
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(sweep_v018_view_as_batch())]))));
        this.reset_active_view();
        Arc::make_mut(&mut this.settings).results.datetime_zone = "+07:00".into();
        let tab = this.active_id();
        if let Some(runtime) = this.workspace.runtime_mut(tab) {
            runtime.cell_detail.right_width = 340.0;
        }
        this.select_grid_cell(tab, crate::grid::CellPosition { row: 0, column });
        this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
        this.set_cell_detail_placement(tab, CellDetailPlacement::Right, cx);
        this.refresh_cell_detail(tab);
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&format!("{name}-panel"), c.handle)?;
    c.mouse(V018_VIEW_AS_BUTTON.0, V018_VIEW_AS_BUTTON.1, gpui::MouseButton::Left);
    c.shot(&format!("{name}-menu"), c.handle)?;
    c.key("escape");
    if let Some(kind) = kind {
        c.with_app(|this, _, cx| {
            let tab = this.active_id();
            this.view_mut(tab).detail_ui.convert.insert(column, kind);
            // The viewer shows the pretty JSON in Formatted: "JSON pretty" is a conversion of the Raw text.
            if kind == crate::cell_value::ConvertKind::JsonPretty {
                this.view_mut(tab).detail_ui.value_mode = crate::cell_value::ValueMode::Raw;
            }
            this.notify_tab(tab, cx);
        });
        c.settle();
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// The tooltip of the time in the result footer: where the query's time went.
fn sweep_v018_timing(c: &mut SweepCapture) -> Result<(), String> {
    sweep_open_orders(c);
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        if let Some(runtime) = this.workspace.runtime_mut(tab) {
            runtime.last_query_ms = Some(87);
            runtime.last_query_stages = Some(crate::query_timing::QueryStages {
                waiting: Some(Duration::from_millis(3)),
                server: Some(Duration::from_millis(52)),
                read: Some(Duration::from_millis(9)),
                prepare: Some(Duration::from_micros(400)),
            });
        }
        cx.notify();
    });
    c.settle();
    sweep_hover_at(c, V018_FOOTER_SUMMARY)?;
    sweep_hover_at(c, (V018_FOOTER_SUMMARY.0 + 2.0, V018_FOOTER_SUMMARY.1))?;
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// `orders` with comments on three columns: the sort menu of a commented header, or the filter's column list.
fn sweep_v018_comments(c: &mut SweepCapture, filter: bool) -> Result<(), String> {
    sweep_open_orders(c);
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        let comments = [("name", "Who placed the order, as typed at the checkout"), ("status", "Lifecycle state of the order"), ("score", "Risk score, 0 to 1")];
        for column in &mut this.workspace.runtime_mut(tab).unwrap().structure_columns {
            if let Some((_, comment)) = comments.iter().find(|(name, _)| *name == column.name) {
                column.comment = Some((*comment).to_owned());
            }
        }
        this.notify_tab(tab, cx);
    });
    c.settle();
    let name = c.name.clone();
    if filter {
        c.mouse(V018_FILTER_BUTTON.0, V018_FILTER_BUTTON.1, gpui::MouseButton::Left);
        c.shot(&format!("{name}-popover"), c.handle)?;
        c.mouse(V018_FILTER_COLUMN.0, V018_FILTER_COLUMN.1, gpui::MouseButton::Left);
    } else {
        c.mouse(V018_SORT_BUTTON_NAME.0, V018_SORT_BUTTON_NAME.1, gpui::MouseButton::Left);
    }
    c.shot(&name, c.handle)
}

/// A bar chart split by a column with 24 values: the 11 largest series and Other (13), with its note.
fn sweep_v018_chart_other(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    c.with_app(|this, _, cx| {
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(sales_batch(600))]))));
        this.reset_active_view();
        let tab = this.active_id();
        this.toggle_chart_presentation(tab, cx);
    });
    for _ in 0..3 {
        c.settle();
    }
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.view_mut(tab).chart.edit_spec_for_test(|spec| spec.series_by = Some(1));
        this.notify_tab(tab, cx);
    });
    for _ in 0..3 {
        c.settle();
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The Filter Keys dialog of a Redis database, with the Delimiter field.
fn sweep_v018_redis_filter(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| {
        let db0 = NavigatorNodeId::Provider { connection: crate::ui_fixture::REDIS_ID.into(), node: "database:0".into() };
        this.open_redis_filter_dialog(db0, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A Redis key tab with the Download menu open.
fn sweep_v018_redis_download(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    let name = c.name.clone();
    c.shot(&format!("{name}-tab"), c.handle)?;
    c.mouse(V018_REDIS_DOWNLOAD.0, V018_REDIS_DOWNLOAD.1, gpui::MouseButton::Left);
    c.shot(&name, c.handle)
}

/// The footer's Export menu: HTML with the other formats.
fn sweep_v018_export_menu(c: &mut SweepCapture) -> Result<(), String> {
    sweep_open_orders(c);
    c.mouse(V018_EXPORT_BUTTON.0, V018_EXPORT_BUTTON.1, gpui::MouseButton::Left);
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A setting far down its page: the page is scrolled with the wheel to the end (the headless window does not scroll to a row).
fn sweep_v018_settings_scrolled(c: &mut SweepCapture, id: &'static str) -> Result<(), String> {
    c.settle();
    c.with_app(|this, window, cx| this.settings_jump_to(id, window, cx));
    c.settle();
    let scroll = gpui::ScrollEvent { position: gpui::point(gpui::px(800.0), gpui::px(500.0)), delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-V018_SETTINGS_SCROLL))), ..Default::default() };
    c.cx.update_window(c.handle, |_, window, app| window.dispatch_event(gpui::PlatformInput::Scroll(scroll), app)).map_err(|error| error.to_string())?;
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}


// ---- 0.1.18, second pass: Run on Databases, Dependencies, Generate Code, the quick structure preview, IBM Db2 ----

/// A session of a Run on Databases sweep: answers after a moment, and a failing target refuses what writes.
struct SweepRunSession {
    fails: bool,
}

impl crate::app::multi_run::runner::TargetSession for SweepRunSession {
    fn begin(&mut self) -> Result<(), crate::app::multi_run::runner::RunFailure> {
        Ok(())
    }

    fn run(&mut self, sql: &str) -> Result<crate::app::multi_run::runner::Outcome, crate::app::multi_run::runner::RunFailure> {
        use crate::app::multi_run::runner::{Outcome, RunFailure};
        std::thread::sleep(Duration::from_millis(30));
        if self.fails && sql.starts_with("UPDATE") {
            return Err(RunFailure::Failed("permission denied for table orders".into()));
        }
        if sql.starts_with("SELECT") {
            let ids: arrow_array::ArrayRef = Arc::new(arrow_array::Int32Array::from(vec![1, 2, 3]));
            let status: arrow_array::ArrayRef = Arc::new(arrow_array::StringArray::from(vec!["x", "x", "shipped"]));
            let batch = arrow_array::RecordBatch::try_from_iter([("id", ids), ("status", status)]).expect("a batch");
            return Ok(Outcome { grid: Some(ArrowGridSource::new(vec![Arc::new(batch)])), affected: 0 });
        }
        Ok(Outcome { grid: None, affected: 3 })
    }

    fn commit(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn rollback(&mut self) -> bool {
        true
    }
}

/// Run on Databases opened from a query tab of the Postgres fixture, five targets checked, the third of them refusing the UPDATE.
fn sweep_v018b_multi_run_open(c: &mut SweepCapture) -> Result<gpui::Entity<crate::app::multi_run::MultiRunView>, String> {
    let editor = sweep_v018_query_editor(c)?;
    let sql = "UPDATE orders SET status = 'shipped' WHERE id < 3;\nSELECT id, status FROM orders ORDER BY id LIMIT 3";
    let failing: Arc<std::sync::Mutex<Option<crate::app::data_transfer::Namespace>>> = Arc::default();
    let refusing = failing.clone();
    c.with_app(|this, window, cx| {
        Arc::make_mut(&mut this.settings).editor.run_scope = crate::settings::RunScope::All;
        this.multi_run_injected = Some(Arc::new(move |namespace: &crate::app::data_transfer::Namespace, _control: Arc<crate::app::structure_edit::apply::ApplyControl>| {
            let fails = refusing.lock().unwrap().as_ref() == Some(namespace);
            Ok(Box::new(SweepRunSession { fails }) as Box<dyn crate::app::multi_run::runner::TargetSession>)
        }));
        let tab = this.workspace.active_tab().map(|tab| tab.id).expect("the query tab");
        this.workspace.tab_mut(tab).expect("the query tab").sql = sql.into();
        editor.update(cx, |state, cx| state.set_value(sql, window, cx));
        this.run_on_databases_from_tab(Some(tab), window, cx);
    });
    c.settle();
    let view = c.with_app(|this, _, _| this.multi_runs.values().next().cloned()).ok_or("no Run on Databases tab")?;
    let all = c.cx.update(|app| view.read(app).namespaces_for_test());
    if all.len() < 3 {
        return Err(format!("the tree lists {} targets", all.len()));
    }
    let chosen: Vec<_> = all.into_iter().take(5).collect();
    *failing.lock().unwrap() = Some(chosen[2].clone());
    c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.choose_for_test(&chosen, cx))).map_err(|error| error.to_string())?;
    c.settle();
    Ok(view)
}

/// Starts the run of the tab and waits until it has ended.
fn sweep_v018b_multi_run_start(c: &mut SweepCapture, view: &gpui::Entity<crate::app::multi_run::MultiRunView>) -> Result<(), String> {
    c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.start(window, cx))).map_err(|error| error.to_string())?;
    sweep_v018b_multi_run_wait(c, view)
}

fn sweep_v018b_multi_run_wait(c: &mut SweepCapture, view: &gpui::Entity<crate::app::multi_run::MultiRunView>) -> Result<(), String> {
    for _ in 0..40 {
        c.settle();
        let snapshot = c.cx.update(|app| view.read(app).snapshot());
        if !snapshot.busy && !snapshot.results.is_empty() {
            c.settle();
            return Ok(());
        }
    }
    Err("the run did not end".into())
}

fn sweep_v018b_multi_run_select(c: &mut SweepCapture, view: &gpui::Entity<crate::app::multi_run::MultiRunView>, wanted: impl Fn(&crate::app::multi_run::runner::Status) -> bool) -> Result<(), String> {
    use crate::app::multi_run::runner::Status;
    let snapshot = c.cx.update(|app| view.read(app).snapshot());
    let at = snapshot.results.iter().position(|(status, ..)| wanted(status)).ok_or_else(|| format!("no such target: {:?}", snapshot.results.iter().map(|(status, ..)| status.clone()).collect::<Vec<Status>>()))?;
    c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.select_result(at, window, cx))).map_err(|error| error.to_string())?;
    c.settle();
    Ok(())
}

/// Run on Databases: `tree` (targets checked, before the run), `mix` (a finished run, ok and refused, then the grid of a target and the
/// error of another), `tx` (manual transactions: waiting for the decision, then rolled back), `confirm` (the Production question).
fn sweep_v018b_multi_run(c: &mut SweepCapture, stage: &str) -> Result<(), String> {
    use crate::app::multi_run::runner::Status;
    let name = c.name.clone();
    let view = sweep_v018b_multi_run_open(c)?;
    match stage {
        "tree" => c.shot(&name, c.handle),
        "mix" => {
            c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.set_options_for_test(true, false, window, cx))).map_err(|error| error.to_string())?;
            sweep_v018b_multi_run_start(c, &view)?;
            c.shot(&format!("{name}-run"), c.handle)?;
            sweep_v018b_multi_run_select(c, &view, |status| *status == Status::Done)?;
            c.shot(&format!("{name}-grid"), c.handle)?;
            sweep_v018b_multi_run_select(c, &view, |status| matches!(status, Status::Failed(_)))?;
            c.shot(&format!("{name}-error"), c.handle)
        }
        "tx" => {
            c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.set_options_for_test(true, true, window, cx))).map_err(|error| error.to_string())?;
            sweep_v018b_multi_run_start(c, &view)?;
            c.shot(&format!("{name}-waiting"), c.handle)?;
            c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.end(false, cx))).map_err(|error| error.to_string())?;
            sweep_v018b_multi_run_wait(c, &view)?;
            c.shot(&format!("{name}-rolled-back"), c.handle)
        }
        _ => {
            c.with_app(|this, _, _| {
                let profile = crate::settings::connection::ConnectionProfile { type_id: crate::settings::connection::PRODUCTION.into(), ..Default::default() };
                this.connection_policy.set_profile(crate::ui_fixture::POSTGRES_ID, profile);
            });
            c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.start(window, cx))).map_err(|error| error.to_string())?;
            c.settle();
            c.shot(&name, c.handle)
        }
    }
}

/// What the catalogs of a server answer to the Dependencies reads of the sweep (rows of a made-up shop).
struct SweepDepCatalog;

impl crate::sql_account::catalog::CatalogSession for SweepDepCatalog {
    fn rows(&mut self, sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let row = |parts: [&str; 6]| parts.iter().map(|part| Some((*part).to_owned())).collect::<Vec<_>>();
        Ok(if sql.contains("pg_depend") && sql.contains("pg_rewrite") && !sql.contains("'uses'") {
            vec![
                row(["used_by", "view", "public", "v_orders", "catalog", "SELECT o.id, o.status FROM public.orders o"]),
                row(["used_by", "matview", "reports", "m_daily", "catalog", "SELECT count(*) FROM public.orders"]),
                row(["used_by", "view", "public", "v_star", "catalog", "SELECT * FROM public.orders"]),
            ]
        } else if sql.contains("FROM pg_proc") {
            vec![
                row(["used_by", "routine", "public", "refresh()", "text", "BEGIN UPDATE public.orders SET status = 'x'; END"]),
                row(["used_by", "routine", "public", "mention()", "text", "BEGIN PERFORM 1 FROM orders; END"]),
            ]
        } else if sql.contains("'related'") {
            vec![row(["related", "column", "public", "invoices", "name", "status"])]
        } else {
            Vec::new()
        })
    }
}

/// The Dependencies dialog of the `orders` table, or of its `status` column: what it uses and what uses it, graded.
fn sweep_v018b_deps(c: &mut SweepCapture, column: bool) -> Result<(), String> {
    c.settle();
    let id = if column {
        NavigatorNodeId::Column { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into(), column: "status".into() }
    } else {
        NavigatorNodeId::Object { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() }
    };
    c.with_app(|this, window, cx| {
        this.seed_connection_tree_scenario();
        this.table_stats_injected = Some(Arc::new(|_: Option<&str>| -> Box<dyn crate::sql_account::catalog::CatalogSession + Send> { Box::new(SweepDepCatalog) }));
        this.open_dependencies(&id, window, cx);
    });
    for _ in 0..6 {
        c.settle();
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// Generate Code on `orders`: Rust, Go and TypeScript, then the template editor open on TypeScript.
fn sweep_v018b_gencode(c: &mut SweepCapture) -> Result<(), String> {
    use crate::codegen::Language;
    c.settle();
    let orders = NavigatorNodeId::Object { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() };
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        this.open_generate_code(&orders, cx);
    });
    for _ in 0..4 {
        c.settle();
    }
    let dialog = crate::app::generate_code::last_dialog().ok_or("the dialog did not open")?;
    let name = c.name.clone();
    c.shot(&format!("{name}-rust"), c.handle)?;
    for (language, tag) in [(Language::Go, "go"), (Language::TypeScript, "typescript")] {
        c.cx.update_window(c.handle, |_, window, app| dialog.update(app, |dialog, cx| dialog.choose_language(language, window, cx))).map_err(|error| error.to_string())?;
        c.settle();
        c.shot(&format!("{name}-{tag}"), c.handle)?;
    }
    c.cx.update_window(c.handle, |_, window, app| dialog.update(app, |dialog, cx| dialog.toggle_editing(window, cx))).map_err(|error| error.to_string())?;
    c.settle();
    c.shot(&format!("{name}-edit"), c.handle)
}

/// The quick structure preview of `orders`: the hover card on its row, or the card Space opens beside the tree.
fn sweep_v018b_quick_preview(c: &mut SweepCapture, space: bool) -> Result<(), String> {
    let orders = NavigatorNodeId::Object { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() };
    c.settle();
    c.with_app(|this, _, cx| {
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    if space {
        c.with_app(|this, _, cx| this.toggle_quick_preview(cx));
        c.settle();
    } else {
        let y = sweep_row_y(c, &orders);
        sweep_hover_at(c, (SWEEP_TREE_X, y))?;
        c.settle();
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The hover card of a connection row (a production connection, connected), of a MongoDB collection (the fixture server's stats and
/// indexes), of one with 64 indexes, of a Redis key (the fixture server's key info), of a SQL table with long names and comments, or of
/// the lowest row with a card that the window shows.
fn sweep_v019_hover_card(c: &mut SweepCapture, subject: &str) -> Result<(), String> {
    c.settle();
    let id = c.with_app(|this, window, cx| {
        let id = match subject {
            "connection" => {
                this.seed_connection_tree_scenario();
                let pg = crate::ui_fixture::POSTGRES_ID;
                this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
                this.connection_policy.set_profile(pg, crate::settings::connection::ConnectionProfile { type_id: crate::settings::connection::PRODUCTION.into(), ..Default::default() });
                this.driver_runtime.server_versions.insert(pg.into(), 160_002);
                NavigatorNodeId::Connection { connection: pg.into() }
            }
            "mongo" | "many-indexes" => {
                if subject == "many-indexes" {
                    let indexes: Vec<_> = (0..64)
                        .map(|index| {
                            let long = index % 3 == 1;
                            crate::mongo_admin::MongoIndexInfo {
                                name: if long { format!("orders_by_customer_and_placement_date_{index:02}") } else { format!("index_{index:02}") },
                                keys: if long {
                                    vec![("customer.account.identifier".into(), "1".into()), ("placement.timestamp.utc".into(), "-1".into()), ("fulfilment.warehouse.region".into(), "1".into())]
                                } else {
                                    vec![(format!("field_{index:02}"), "1".into())]
                                },
                                unique: index % 4 == 0,
                                sparse: false,
                                ttl_seconds: (index % 5 == 2).then_some(3600),
                                partial_filter: None,
                            }
                        })
                        .collect();
                    this.quick_preview.mongo_source = Some(Arc::new(move || Box::new(crate::app::quick_facts::FixtureMongo { indexes: Ok(indexes.clone()) })));
                }
                this.seed_connection_tree_scenario();
                let mongo = crate::ui_fixture::MONGO_ID;
                if let Some(generation) = this.sessions.begin_connect(mongo) {
                    this.sessions.finish_connect(mongo, generation, Ok(()));
                }
                this.navigator.visible_rows().into_iter().find(|row| row.label == "fixture_collection_00").map(|row| row.id).unwrap_or(NavigatorNodeId::Connection { connection: mongo.into() })
            }
            "table-comments" | "bottom-row" => {
                this.seed_connection_tree_scenario();
                this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
                let orders = NavigatorNodeId::Object { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() };
                if subject == "table-comments" {
                    let mut properties = crate::ui_fixture_properties::table_properties(crate::ui_scenario::FixtureKind::Sample, crate::ui_fixture::POSTGRES_ID, "public", "orders").expect("the fixture table");
                    for column in &mut properties.columns {
                        if column.name == "status" {
                            column.comment = Some("Lifecycle state of the order: new, paid, packed, shipped, delivered, returned or cancelled by the customer".into());
                        }
                        if column.name == "payload" {
                            column.name = "payload_of_the_checkout_request_as_received".into();
                        }
                    }
                    this.quick_preview_seed(&orders, properties);
                    orders
                } else {
                    // Rows of 28 px below the tree's top: the last one the window shows whole.
                    let visible = ((f32::from(window.viewport_size().height) - SWEEP_TREE_TOP) / SWEEP_ROW_HEIGHT) as usize - 1;
                    this.navigator.visible_rows().into_iter().take(visible).filter(|row| this.quick_preview_row(&row.id)).last().map_or(orders, |row| row.id)
                }
            }
            _ => {
                let database = NavigatorNodeId::Provider { connection: crate::ui_fixture::REDIS_ID.into(), node: "database:0".into() };
                crate::navigator::provider_child_id(&database, &format!("key:0:{}", crate::redis::encode_key(b"user:1001")))
            }
        };
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
        id
    });
    c.settle();
    let y = sweep_row_y(c, &id);
    sweep_hover_at(c, (SWEEP_TREE_X, y))?;
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The New Connection picker on its Relational category with the IBM Db2 tile chosen, or the form of an IBM Db2 connection with a URL pasted
/// (its options in the URL parameters row).
fn sweep_v018b_db2_dialog(c: &mut SweepCapture, form: bool) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile("db2", window, cx));
    c.settle();
    let name = c.name.clone();
    if !form {
        return c.shot_all(&name);
    }
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("db2://db2inst1:s3cret@db.example.com:50443/SAMPLE?tls=true&ca_cert=%2Fca.pem&server_name=db.internal&security=encrypted&connect_timeout=7");
    c.shot_all(&name)
}

/// A Db2 connection in the sidebar (the fixture's, made one): its schema groups and a table that is an alias, then the command palette on it.
fn sweep_v018b_db2_sidebar(c: &mut SweepCapture, palette: bool) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{object_child, KindOfObject};
    let pg = crate::ui_fixture::POSTGRES_ID;
    let alias = NavigatorNodeId::Object { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), object: "ORDERS_NOW".into() };
    c.settle();
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(pg)).expect("the fixture connection");
        saved.kind = ConnectionKind::Db2;
        saved.name = "Db2 sales".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
        this.seed_connection_tree_scenario();
        this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() });
        // The tables of the schema, with an alias among them (a Db2 alias lists with the tables).
        let tables = NavigatorNodeId::ObjectGroup { connection: pg.into(), database: "warehouse".into(), schema: "public".into(), group: ObjectGroup::Tables };
        if let Some(request) = this.navigator.reload_children(&tables) {
            if let Some(generation) = this.navigator.load_generation(&request) {
                let children = ["CUSTOMERS", "ORDERS", "ORDERS_NOW"].iter().map(|name| object_child(pg, "warehouse", "public", name, KindOfObject::Table)).collect();
                this.navigator.apply_load(&request, generation, Ok(children));
            }
        }
        this.navigator.select_visible(&alias, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    if !palette {
        return c.shot(&name, c.handle);
    }
    c.with_app(|this, window, cx| this.toggle_command_palette(window, cx));
    c.settle();
    c.type_text("db2");
    c.shot_all(&name)
}

// ---- 0.1.23: Trino ----

/// The New Connection picker with the Trino tile chosen (Analytics), or the form of a Trino connection with a URL pasted (the Secure switch
/// and the CA file are on the Connection tab, the session properties under the catalog and schema).
fn sweep_v023_trino_dialog(c: &mut SweepCapture, form: bool) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile("trino", window, cx));
    c.settle();
    let name = c.name.clone();
    if !form {
        return c.shot_all(&name);
    }
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("trino://analyst:s3cret@trino.example.com:8443/iceberg/sales?secure=true&query_max_run_time=5m");
    c.shot_all(&name)
}

/// The form of a Trino connection with a password and the SSH tunnel on, after Test: TLS cannot go through the tunnel, so the form says the
/// password and the tunnel do not go together (the status the Test button writes).
fn sweep_v023_trino_tunnel_password(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connection_form::ConnectionFormState;
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| {
        inputs.pick_tile("trino", window, cx);
        inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx);
        inputs.ssh.enabled.set(true);
        inputs.uri.update(cx, |state, cx| state.focus(window, cx));
    });
    c.settle();
    c.type_text("trino://analyst:s3cret@trino.internal.example.com/iceberg/sales");
    let message = c
        .with_app(|_, _, cx| inputs.read_form(cx, ConnectionFormState::new(crate::connections::ConnectionKind::Trino)).validate())
        .err()
        .ok_or("the form was accepted")?;
    *inputs.test_status.borrow_mut() = crate::connection_dialog::TestStatus::Failure(message);
    c.with_app(|_, window, _| window.refresh());
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// A Trino server in the sidebar: the catalogs under the connection, the schemas of one, the tables, views and materialized views of a schema
/// and the columns of a table (no keys, indexes or triggers: Trino reports none).
fn sweep_v023_trino_sidebar(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{database_child, object_child, object_group_id, schema_child, KindOfObject, LoadedChild, NavigatorState};
    c.settle();
    let (connection, database) = (uuid::Uuid::new_v4().to_string(), "iceberg");
    c.with_app(|this, _, cx| {
        let id = uuid::Uuid::parse_str(&connection).expect("a uuid");
        this.saved_connections.insert(
            0,
            SavedConnection { id, name: "Trino analytics".into(), uri: "trino://analyst@trino.example.com:8443/iceberg?secure=true".into(), kind: ConnectionKind::Trino, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None },
        );
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.sync_sidebar_connections(cx);
        let load = |navigator: &mut NavigatorState, id: &NavigatorNodeId, children: Vec<LoadedChild>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.generation();
                navigator.apply_load(&request, generation, Ok(children));
            }
        };
        let root = NavigatorNodeId::Connection { connection: connection.clone() };
        load(&mut this.navigator, &root, ["iceberg", "jmx", "memory", "system", "tpch"].iter().map(|name| database_child(&connection, name)).collect());
        let database_id = NavigatorNodeId::Database { connection: connection.clone(), database: database.into() };
        load(&mut this.navigator, &database_id, ["information_schema", "marketing", "sales"].iter().map(|name| schema_child(&connection, database, name)).collect());
        let schema = NavigatorNodeId::Schema { connection: connection.clone(), database: database.into(), schema: "sales".into() };
        this.navigator.toggle_expansion(&schema);
        let objects = |names: &[&str], kind| names.iter().map(|name| object_child(&connection, database, "sales", name, kind)).collect::<Vec<_>>();
        for (group, children) in [
            (ObjectGroup::Tables, objects(&["customers", "order_items", "orders"], KindOfObject::Table)),
            (ObjectGroup::Views, objects(&["big_orders"], KindOfObject::View)),
            (ObjectGroup::MaterializedViews, objects(&["daily_totals"], KindOfObject::MaterializedView)),
        ] {
            load(&mut this.navigator, &object_group_id(&connection, database, "sales", group), children);
        }
        let orders = NavigatorNodeId::Object { connection: connection.clone(), database: database.into(), schema: "sales".into(), object: "orders".into() };
        this.navigator.toggle_expansion(&orders);
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The fixture's PostgreSQL connection made a Trino one (the kind decides what Explain, the Process List and the dashboard do).
fn sweep_make_trino(c: &mut SweepCapture) {
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Trino;
        saved.name = "Trino analytics".into();
        saved.uri = "trino://analyst@trino.example.com:8443/iceberg?secure=true".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    c.settle();
}

/// The rows of a table in a grid of a Trino connection (the fixture's rows: the connection is the only thing made Trino): the statement
/// is Trino's `LIMIT`, written under its schema, and the editor completes with Trino's vocabulary.
fn sweep_v023_trino_grid(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_trino(c);
    c.with_app(|this, _, cx| {
        if let Some(tab) = this.workspace.active_tab_mut() {
            tab.database = "iceberg".into();
            tab.schema = Some("sales".into());
            tab.collection = "orders".into();
            tab.title = "orders".into();
            tab.sql = "SELECT * FROM \"sales\".\"orders\"\nLIMIT 50".into();
        }
        cx.notify();
    });
    c.settle();
    c.with_app(|this, window, cx| {
        let tab = this.workspace.active_tab()?.id;
        let editor = this.query_editors.by_tab.get(&tab)?.clone();
        editor.update(cx, |state, cx| state.focus(window, cx));
        Some(())
    })
    .ok_or("the fixture tab has no editor")?;
    c.key("cmd-a");
    c.type_text("SELECT * FROM \"sales\".\"orders\" WHERE placed >= DATE '2024-09-01' LIMIT 50");
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The Plan view of a Trino statement (the distributed plan as a real server printed it: its fragments hang below the `RemoteSource`s).
fn sweep_v023_trino_explain(c: &mut SweepCapture) -> Result<(), String> {
    sweep_explain_plan(c, crate::connections::ConnectionKind::Trino, engine_plan::ExplainDialect::Trino, "trino/join_estimate.json", 12)
}

/// A Trino coordinator for the Process List: a report that has run for minutes, a query that waits in the queue, a short one and the app's own.
struct SweepTrinoServer;

impl crate::app::process_list::ProcessSession for SweepTrinoServer {
    fn rows(&mut self, _: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let row = |cells: &[&str]| -> Vec<Option<String>> { cells.iter().map(|cell| Some((*cell).to_owned())).collect() };
        // id, user, state, seconds, application, statement, own.
        Ok(vec![
            row(&["20261217_083012_00412_k4mpa", "analyst", "RUNNING", "312.4", "trino-cli", "SELECT c.name, sum(o.total) FROM iceberg.sales.orders o JOIN iceberg.sales.customers c ON c.id = o.customer_id GROUP BY c.name ORDER BY 2 DESC", "false"]),
            row(&["20261217_083500_00431_k4mpa", "etl", "RUNNING", "14.8", "airflow", "INSERT INTO iceberg.marketing.daily SELECT date_trunc('day', placed), count(*) FROM iceberg.sales.orders GROUP BY 1", "false"]),
            row(&["20261217_083655_00440_k4mpa", "dashboard", "QUEUED", "3.1", "superset", "SELECT * FROM iceberg.sales.big_orders", "false"]),
            row(&["20261217_083658_00441_k4mpa", "analyst", "RUNNING", "0.2", "tablex", "/*tablex:process-list*/ SELECT query_id, \"user\", state FROM system.runtime.queries", "true"]),
        ])
    }

    fn run(&mut self, _: &str) -> Result<(), crate::sql_account::catalog::ReadError> {
        Ok(())
    }
}

/// The Process List of a Trino server: the queries of the cluster that are not over, each with Cancel Query (no session to end).
fn sweep_v023_trino_processes(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_trino(c);
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        this.process_list_injected = Some(Arc::new(|| -> Box<dyn crate::app::process_list::ProcessSession> { Box::new(SweepTrinoServer) })
            as Arc<crate::app::process_list::InjectedSession>);
        this.open_process_list(crate::ui_fixture::POSTGRES_ID, window, cx);
    });
    for _ in 0..10 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

// ---- 0.1.21: Firebird ----

/// The New Connection picker with the Firebird tile chosen, or the form of a Firebird connection with a URL pasted (the character set,
/// the role and the wire encryption have fields of their own).
fn sweep_v021_firebird_dialog(c: &mut SweepCapture, form: bool, scrolled: bool) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile("firebird", window, cx));
    c.settle();
    let name = c.name.clone();
    if !form {
        return c.shot_all(&name);
    }
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("firebird://SYSDBA:s3cret@db.example.com:3050//var/lib/firebird/data/ledger.fdb?charset=WIN1252&role=REPORTER&wire_crypt=required&connect_timeout=7");
    if scrolled {
        // The options under the database: character set, role and wire encryption.
        c.wheel(680.0, 400.0, 3000.0);
    }
    c.shot_all(&name)
}

/// A Firebird database in the sidebar, walked the way its driver answers: no schema (the database lists its groups), one object of
/// each kind, the folders of a table. With `ddl`, the source of its procedure open beside it.
fn sweep_v021_firebird_sidebar(c: &mut SweepCapture, ddl: bool) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{database_child, implicit_schema_for_capture, object_child, object_group_id, schema_object_child, KindOfObject, LoadedChild, NavigatorState, SchemaObjectKind, SchemaObjectRef};
    c.settle();
    let (connection, database) = (uuid::Uuid::new_v4().to_string(), "ledger.fdb");
    let procedure = c.with_app(|this, _, cx| {
        let id = uuid::Uuid::parse_str(&connection).expect("a uuid");
        this.saved_connections.insert(
            0,
            SavedConnection { id, name: "Firebird ledger".into(), uri: "firebird://SYSDBA@db.example.com//var/lib/firebird/data/ledger.fdb".into(), kind: ConnectionKind::Firebird, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None },
        );
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.sync_sidebar_connections(cx);
        let load = |navigator: &mut NavigatorState, id: &NavigatorNodeId, children: Vec<LoadedChild>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.generation();
                navigator.apply_load(&request, generation, Ok(children));
            }
        };
        let root = NavigatorNodeId::Connection { connection: connection.clone() };
        load(&mut this.navigator, &root, vec![database_child(&connection, database)]);
        let database_id = NavigatorNodeId::Database { connection: connection.clone(), database: database.into() };
        load(&mut this.navigator, &database_id, vec![implicit_schema_for_capture(&connection, database)]);
        let schema = NavigatorNodeId::Schema { connection: connection.clone(), database: database.into(), schema: String::new() };
        this.navigator.toggle_expansion(&schema);
        let named = |group: ObjectGroup, kind: SchemaObjectKind, label: &str, table: Option<&str>| {
            let reference = SchemaObjectRef { database: Some(database.into()), schema: Some(String::new()), kind, name: label.into(), arguments: None, table: table.map(str::to_owned), identity: None };
            schema_object_child(&connection, database, "", group, &format!("{kind:?}:{label}"), label, reference)
        };
        let tables = |names: &[&str], kind| names.iter().map(|name| object_child(&connection, database, "", name, kind)).collect::<Vec<_>>();
        for (group, children) in [
            (ObjectGroup::Tables, tables(&["CUSTOMERS", "ORDERS", "ORDER_ITEMS"], KindOfObject::Table)),
            (ObjectGroup::Views, tables(&["V_BIG_ORDERS"], KindOfObject::View)),
            (ObjectGroup::Functions, vec![named(ObjectGroup::Functions, SchemaObjectKind::Function, "F_DOUBLE", None)]),
            (ObjectGroup::Procedures, vec![named(ObjectGroup::Procedures, SchemaObjectKind::Procedure, "P_ORDER_COUNT", None)]),
            (ObjectGroup::Sequences, vec![named(ObjectGroup::Sequences, SchemaObjectKind::Sequence, "SEQ_ORDER_NO", None)]),
            (ObjectGroup::Triggers, vec![named(ObjectGroup::Triggers, SchemaObjectKind::Trigger, "TR_ORDERS_BI", Some("ORDERS"))]),
            (ObjectGroup::Packages, vec![named(ObjectGroup::Packages, SchemaObjectKind::Package, "PKG_UTIL", None)]),
            (ObjectGroup::Domains, vec![named(ObjectGroup::Domains, SchemaObjectKind::Type, "D_EMAIL", None)]),
            (ObjectGroup::Exceptions, vec![named(ObjectGroup::Exceptions, SchemaObjectKind::Event, "E_NEGATIVE_TOTAL", None)]),
        ] {
            load(&mut this.navigator, &object_group_id(&connection, database, "", group), children);
        }
        let orders = NavigatorNodeId::Object { connection: connection.clone(), database: database.into(), schema: String::new(), object: "ORDERS".into() };
        this.navigator.toggle_expansion(&orders);
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
        crate::navigator::schema_object_id(&connection, database, "", ObjectGroup::Procedures, &format!("{:?}:P_ORDER_COUNT", SchemaObjectKind::Procedure))
    });
    c.settle();
    let name = c.name.clone();
    if ddl {
        c.with_app(|this, _, cx| this.open_schema_object_source(&procedure, "P_ORDER_COUNT", cx));
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// The rows of a table in a grid of a Firebird connection (the fixture's rows: the connection is the only thing made Firebird).
fn sweep_v021_firebird_grid(c: &mut SweepCapture) -> Result<(), String> {
    let pg = crate::ui_fixture::POSTGRES_ID;
    c.with_app(|this, _, cx| {
        if let Some(saved) = this.saved_connections.iter_mut().find(|saved| saved.matches_id(pg)) {
            saved.kind = crate::connections::ConnectionKind::Firebird;
            saved.name = "Firebird ledger".into();
        }
        // The tab of the fixture, as a Firebird table has it: no schema, a bare name.
        if let Some(tab) = this.workspace.active_tab_mut() {
            tab.database = "ledger.fdb".into();
            tab.schema = Some(String::new());
            tab.collection = "ORDERS".into();
            tab.title = "ORDERS".into();
            tab.sql = "SELECT * FROM \"ORDERS\"\nFETCH FIRST 50 ROWS ONLY".into();
        }
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
        cx.notify();
    });
    c.settle();
    // The editor holds the statement the grid came from: Firebird's paging, no schema.
    c.with_app(|this, window, cx| {
        let tab = this.workspace.active_tab()?.id;
        let editor = this.query_editors.by_tab.get(&tab)?.clone();
        editor.update(cx, |state, cx| state.focus(window, cx));
        Some(())
    })
    .ok_or("the fixture tab has no editor")?;
    c.key("cmd-a");
    c.type_text("SELECT * FROM \"ORDERS\" FETCH FIRST 50 ROWS ONLY");
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The fixture's PostgreSQL connection made a Firebird one (the kind decides what Explain, the Process List, the dashboard and Backup do).
fn sweep_make_firebird(c: &mut SweepCapture) {
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Firebird;
        saved.name = "Firebird ledger".into();
        saved.uri = "firebird://SYSDBA@db.example.com:3050//var/lib/firebird/data/ledger.fdb".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    c.settle();
}

/// The Plan view of a Firebird statement (the explained plan as a real server printed it, with its sub-query), as the tree or, with
/// `diagram`, the Explain Diagram.
fn sweep_v021_firebird_explain(c: &mut SweepCapture, diagram: bool) -> Result<(), String> {
    c.with_app(|this, _, cx| {
        let mut settings = (**this.settings).clone();
        settings.results.plan_diagram = diagram;
        *this.settings = Arc::new(settings);
        cx.notify();
    });
    sweep_explain_plan(c, crate::connections::ConnectionKind::Firebird, engine_plan::ExplainDialect::Firebird, "firebird/join_estimate.txt", 7)
}

/// A Firebird server for the Process List: an attachment that runs a long report, one that waits for its next request, a service
/// and the app's own.
struct SweepFirebirdServer;

impl crate::app::process_list::ProcessSession for SweepFirebirdServer {
    fn rows(&mut self, _: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        let row = |cells: &[&str]| -> Vec<Option<String>> { cells.iter().map(|cell| Some((*cell).to_owned())).collect() };
        // id, user, status, seconds of the statement, address, application, attached at, oldest transaction, own, statement.
        let attachment = |id: &str, user: &str, status: &str, seconds: &str, address: &str, application: &str, transaction: &str, own: &str, query: &str| {
            row(&[id, user, status, seconds, address, application, "2026-12-10 08:30:00", transaction, own, query])
        };
        Ok(vec![
            attachment("41", "ORDERS_APP", "idle", "0", "10.0.0.5/52114", "/opt/orders/bin/orders-service", "", "0", ""),
            attachment("42", "REPORTING", "active", "310", "10.0.0.7/40872", "/usr/bin/python3", "2026-12-10 09:00:10", "0", "SELECT c.name, SUM(o.total) FROM orders o JOIN customers c ON c.id = o.customer_id GROUP BY c.name ORDER BY 2 DESC"),
            attachment("43", "ORDERS_APP", "active", "2", "10.0.0.5/52120", "/opt/orders/bin/orders-service", "2026-12-10 09:04:58", "0", "UPDATE orders SET status = 'paid' WHERE id = 1001"),
            attachment("44", "ORDERS_APP", "idle", "0", "10.0.0.5/52131", "/opt/orders/bin/orders-service", "2026-12-10 08:41:02", "0", ""),
            attachment("47", "SYSDBA", "active", "0", "10.0.0.9/41022", "tablex", "2026-12-10 09:05:00", "1", "SELECT CAST(a.MON$ATTACHMENT_ID AS VARCHAR(20)) FROM MON$ATTACHMENTS a"),
        ])
    }

    fn run(&mut self, _: &str) -> Result<(), crate::sql_account::catalog::ReadError> {
        Ok(())
    }
}

/// The Process List of a Firebird database: the attachments of `MON$ATTACHMENTS` with the statement each is running.
fn sweep_v021_firebird_processes(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_firebird(c);
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        this.process_list_injected = Some(Arc::new(|| -> Box<dyn crate::app::process_list::ProcessSession> { Box::new(SweepFirebirdServer) })
            as Arc<crate::app::process_list::InjectedSession>);
        this.open_process_list(crate::ui_fixture::POSTGRES_ID, window, cx);
    });
    for _ in 0..10 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// The fed history of a Firebird database: 180 readings five seconds apart, with waves so every card has a line to look at.
fn sweep_firebird_dash_history() -> Vec<crate::app::dashboard::Sample> {
    use crate::app::dashboard::{Raw, Replication, Sample, Top};
    let (mut next_tx, mut reads, mut writes, mut fetches, mut sequential, mut indexed) = (5.0e6, 9.0e5, 4.0e4, 9.0e7, 3.0e8, 4.0e7);
    let (mut inserted, mut updated, mut deleted, mut waits) = (1.0e5, 6.0e4, 8.0e3, 120.0);
    let mut samples = Vec::new();
    for k in 1..=180u32 {
        let (t, at) = (f64::from(k), f64::from(k) * 5.0);
        let wave = |period: f64, amp: f64| (t / period).sin() * amp;
        next_tx += (22.0 + wave(6.0, 9.0)) * 5.0;
        reads += (180.0 + wave(9.0, 90.0)) * 5.0;
        writes += (14.0 + wave(7.0, 8.0)) * 5.0;
        fetches += (21000.0 + wave(5.0, 6000.0)) * 5.0;
        sequential += (48000.0 + wave(10.0, 20000.0)) * 5.0;
        indexed += (6500.0 + wave(12.0, 2500.0)) * 5.0;
        inserted += (30.0 + wave(7.0, 25.0)) * 5.0;
        updated += (18.0 + wave(9.0, 12.0)) * 5.0;
        deleted += (3.0 + wave(11.0, 2.5)) * 5.0;
        waits += if k % 17 < 3 { 2.0 } else { 0.0 };
        let values: Vec<(&'static str, f64)> = vec![
            ("att_active", (6.0 + wave(7.0, 4.0)).round().max(0.0)),
            ("att_idle", (28.0 + wave(13.0, 5.0)).round()),
            ("att_idle_tx", (2.0 + wave(19.0, 2.0)).round().max(0.0)),
            ("longest_query", (14.0 + wave(11.0, 12.0)).max(0.0)),
            ("next_tx", next_tx),
            ("tx_gap", 40.0 + t * 3.0 + wave(15.0, 25.0)),
            ("db_size", 4.0e9 + t * 2.0e6),
            ("page_reads", reads),
            ("page_writes", writes),
            ("page_fetches", fetches),
            ("cache_hits", fetches - reads),
            ("seq_reads", sequential),
            ("idx_reads", indexed),
            ("rec_inserts", inserted),
            ("rec_updates", updated),
            ("rec_deletes", deleted),
            ("rec_waits", waits),
            ("mem_used", 6.0e7 + wave(17.0, 4.0e6)),
            ("mem_max", 8.0e7 + t * 1.0e5),
        ];
        samples.push(Sample { raw: Raw { at, values }, top: Top::Hidden, repl: Replication::Hidden });
    }
    samples
}

/// The Server Dashboard of a Firebird database that has run for 15 minutes.
fn sweep_v021_firebird_dashboard(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_firebird(c);
    let name = c.name.clone();
    SWEEP_DASH_NOW.store(0, std::sync::atomic::Ordering::Relaxed);
    c.with_app(|this, window, cx| {
        // The debug fps counter is not part of a README shot.
        Arc::make_mut(&mut this.settings).appearance.show_fps = false;
        this.dashboard_injected = Some(Arc::new(crate::app::dashboard::Injected {
            make: Box::new(|| Box::new(SweepDash) as Box<dyn crate::app::dashboard::DashSession>),
            clock: Arc::new(|| f64::from(SWEEP_DASH_NOW.fetch_add(5, std::sync::atomic::Ordering::Relaxed))),
        }));
        this.open_dashboard(crate::ui_fixture::POSTGRES_ID, window, cx);
        let view = this.dashboards.values().next().cloned().expect("a Server Dashboard tab");
        view.update(cx, |view, _| view.stop_clock());
    });
    let view = c.with_app(|this, _, _| this.dashboards.values().next().cloned().expect("a Server Dashboard tab"));
    for _ in 0..500 {
        if c.cx.update(|app| view.read(app).snapshot().samples) >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        c.settle();
    }
    for sample in sweep_firebird_dash_history() {
        c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.feed(sample, cx))).unwrap();
    }
    for _ in 0..8 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// The Backup (or, with `restore`, the Restore) wizard of a Firebird database on its Settings step, with a fake `gbak` that only answers `-z`.
fn sweep_v021_firebird_backup(c: &mut SweepCapture, restore: bool) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    sweep_make_firebird(c);
    let name = c.name.clone();
    let dir = std::env::temp_dir().join(format!("tablex-sweep-firebird-backup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let gbak = dir.join("gbak");
    std::fs::write(&gbak, "#!/bin/sh\necho 'gbak:gbak version LI-V5.0.4.1812 Firebird 5.0'\n").map_err(|error| error.to_string())?;
    std::fs::set_permissions(&gbak, std::fs::Permissions::from_mode(0o755)).map_err(|error| error.to_string())?;
    let archive = dir.join("ledger-20261210.fbk");
    std::fs::write(&archive, [0x00, 0x02, 0x04, 0x0b, 0, 0, 0, 4]).map_err(|error| error.to_string())?;
    let connection = crate::ui_fixture::POSTGRES_ID;
    let path = gbak.display().to_string();
    c.with_app(|this, _, cx| {
        let mut settings = (**this.settings).clone();
        settings.query.gbak_path = path;
        *this.settings = Arc::new(settings);
        this.driver_runtime.session_uris.insert(connection.into(), engine_connect::records::RuntimeUri::new("firebird://SYSDBA@db.example.com:3050//var/lib/firebird/data/ledger.fdb".to_owned()));
        cx.notify();
    });
    c.settle();
    let target = crate::app::data_transfer::Namespace { connection: connection.into(), database: "ledger.fdb".into(), schema: String::new() };
    let init = crate::app::backup::BackupInit { mode: if restore { crate::app::backup::Mode::Restore } else { crate::app::backup::Mode::Backup }, target, tables: Vec::new(), archive: restore.then(|| archive.clone()) };
    c.with_app(|this, window, cx| this.open_backup(init, window, cx));
    for _ in 0..6 {
        c.settle();
    }
    let wizard = c.with_app(|this, _, _| this.backups.values().next().cloned().expect("the wizard"));
    c.cx.update_window(c.handle, |_, window, app| wizard.update(app, |view, cx| view.next(window, cx))).unwrap();
    for _ in 0..4 {
        c.settle();
    }
    let shot = c.shot(&name, c.handle);
    let _ = std::fs::remove_dir_all(&dir);
    shot
}

/// The completion list on function names, whose details are long: cut with an ellipsis at the edge of the popup.
fn sweep_v018b_completion_detail(c: &mut SweepCapture) -> Result<(), String> {
    let _editor = sweep_v018_query_editor(c)?;
    c.type_text("select date_");
    let name = c.name.clone();
    c.shot(&name, c.handle)?;
    c.key("escape");
    c.key("cmd-a");
    c.type_text("select * from orders o where o.");
    c.shot(&format!("{name}-columns"), c.handle)
}


// ---- 0.1.19: the Run split button ----

/// The caret of the Run split button (points of the 1360 x 860 window; the headless window cannot say where an element is):
/// in the Mongo script toolbar, and in the SQL editor's header.
const V019_MONGO_RUN_CARET: (f32, f32) = (335.0, 127.0);
const V019_SQL_RUN_CARET: (f32, f32) = (1071.0, 123.0);

/// The menu of the Run caret open: in the Mongo script toolbar (the capture seed opens the tab), or in a SQL editor with a script.
fn sweep_v019_run_split(c: &mut SweepCapture, sql: bool) -> Result<(), String> {
    let caret = if sql {
        let editor = sweep_v018_query_editor(c)?;
        c.with_app(|_, window, cx| {
            editor.update(cx, |state, cx| {
                state.set_value("select id, name from orders;\nupdate orders set status = 'shipped' where id = 1;\nselect count(*) from orders", window, cx);
                state.focus(window, cx);
            })
        });
        c.settle();
        V019_SQL_RUN_CARET
    } else {
        c.settle();
        V019_MONGO_RUN_CARET
    };
    c.mouse(caret.0, caret.1, gpui::MouseButton::Left);
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

// ---- user dashboards (0.1.22): view mode, edit mode and the widget editor, with scripted data --------------------------------

/// What the dashboards of the sweep read: a table per widget, by the marker its query carries.
fn sweep_dashboard_runner(job: crate::app::user_dashboard::run::Job) -> Result<crate::app::user_dashboard::run::WidgetData, String> {
    use arrow_array::{ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    let text = |name: &str| Field::new(name, DataType::Utf8, false);
    let int = |name: &str| Field::new(name, DataType::Int64, true);
    let batch = if job.statement.contains("by_day") {
        let days: Vec<String> = (1..=14).map(|day| format!("2026-03-{day:02}")).collect();
        let orders: Vec<i64> = [42, 51, 47, 60, 72, 66, 80, 77, 91, 85, 99, 104, 96, 112].to_vec();
        RecordBatch::try_new(Arc::new(Schema::new(vec![text("day"), int("orders")])), vec![Arc::new(StringArray::from(days)) as ArrayRef, Arc::new(Int64Array::from(orders))])
    } else if job.statement.contains("by_region") {
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![text("region"), Field::new("revenue", DataType::Float64, true)])),
            vec![Arc::new(StringArray::from(vec!["EU", "US", "APAC", "LATAM"])) as ArrayRef, Arc::new(Float64Array::from(vec![182_400.5, 241_000.0, 96_250.25, 41_980.0]))],
        )
    } else if job.statement.contains("open_orders") {
        RecordBatch::try_new(Arc::new(Schema::new(vec![int("open_orders")])), vec![Arc::new(Int64Array::from(vec![1_284])) as ArrayRef])
    } else {
        let ids: Vec<i64> = (1001..=1012).collect();
        let who: Vec<String> = ids.iter().map(|id| format!("customer-{id}")).collect();
        let total: Vec<i64> = ids.iter().map(|id| (id % 7 + 1) * 120).collect();
        RecordBatch::try_new(Arc::new(Schema::new(vec![int("id"), text("customer"), int("total")])), vec![Arc::new(Int64Array::from(ids)) as ArrayRef, Arc::new(StringArray::from(who)), Arc::new(Int64Array::from(total))])
    }
    .map_err(|error| error.to_string())?;
    Ok(crate::app::user_dashboard::run::WidgetData::new(&job.widget, batch, &[None, None, None], false, 7, 512, &job.cancelled))
}

fn sweep_user_dashboard_file() -> engine_connect::dashboard::Dashboard {
    use engine_connect::dashboard::{Dashboard, Filter, FilterKind, Widget};
    let mut dashboard = Dashboard::new("Sales overview");
    dashboard.refresh = "1m".into();
    let mut region = Filter::new("region", FilterKind::Choice);
    region.default = "EU".into();
    region.choices = vec!["EU".into(), "US".into(), "APAC".into()];
    dashboard.filters.push(region);
    let mut period = Filter::new("period", FilterKind::DateRange);
    period.default = "2026-03-01..2026-03-14".into();
    dashboard.filters.push(period);
    let place = |title: &str, query: &str, view: &str, x: u32, y: u32, w: u32, h: u32, columns: (&str, &[&str])| {
        let mut widget = Widget::new(title);
        widget.connection = crate::ui_fixture::POSTGRES_ID.into();
        widget.database = "warehouse".into();
        widget.query = query.into();
        widget.view = view.into();
        widget.columns.x = columns.0.into();
        widget.columns.y = columns.1.iter().map(|name| (*name).to_owned()).collect();
        widget.layout = engine_connect::dashboard::Layout { x, y, w, h, ..Default::default() };
        widget
    };
    dashboard.widgets.push(place("Orders per day", "SELECT day, orders FROM by_day WHERE region = :region", "line", 0, 0, 8, 4, ("day", &["orders"])));
    let mut open = place("Open orders", "SELECT count(*) AS open_orders FROM open_orders", "number", 8, 0, 4, 2, ("", &[]));
    open.columns.value = "open_orders".into();
    dashboard.widgets.push(open);
    dashboard.widgets.push(place("Revenue by region", "SELECT region, revenue FROM by_region", "pie", 8, 2, 4, 4, ("region", &["revenue"])));
    dashboard.widgets.push(place("Revenue", "SELECT region, revenue FROM by_region", "bar", 0, 4, 4, 4, ("region", &["revenue"])));
    dashboard.widgets.push(place("Latest orders", "SELECT id, customer, total FROM latest", "table", 4, 4, 4, 4, ("", &[])));
    dashboard
}

fn sweep_dashboards(c: &mut SweepCapture, mode: &str) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| {
        // The debug fps counter is not part of a shot shown to people.
        Arc::make_mut(&mut this.settings).appearance.show_fps = false;
        this.user_dashboards.runner = Some(Arc::new(sweep_dashboard_runner));
        let data = crate::platform::app_data_dir().expect("a data dir");
        let store = engine_connect::dashboard::Store::general(&data);
        let slug = store.create(&sweep_user_dashboard_file()).expect("the dashboard file is written");
        let place = this.user_dashboard_places().into_iter().next().expect("a place");
        this.open_user_dashboard(&place, &slug, window, cx);
    });
    for _ in 0..10 {
        c.settle();
    }
    let view = c.with_app(|this, _, _| this.user_dashboards.views.values().next().cloned().expect("a dashboard tab"));
    let id = view.read_with(&c.cx, |view, _| view.dashboard().widgets[0].id.clone());
    c.cx.update_window(c.handle, |_, window, app| {
        view.update(app, |view, cx| {
            match mode {
                "view" => {}
                "edit" => view.set_edit_for_test(true, cx),
                _ => view.open_widget_editor(Some(id.clone()), window, cx),
            }
        })
    })
    .map_err(|error| error.to_string())?;
    for _ in 0..10 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

// ---- DynamoDB ----

/// The DynamoDB form: the picker's tile, then the empty form and one a URL with temporary keys filled (region, access key id,
/// the secret and the session token masked, profile, endpoint; no TLS or Tunnel tab).
fn sweep_connection_dynamodb(c: &mut SweepCapture) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile("dynamodb", window, cx));
    c.settle();
    let name = c.name.clone();
    c.shot_all(&format!("{name}-picker"))?;
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.shot_all(&format!("{name}-empty"))?;
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("dynamodb://ASIAEXAMPLEKEYID:wJalrEXAMPLEKEY@eu-west-1?session_token=FwoGZEXAMPLETOKEN&endpoint=http%3A%2F%2Flocalhost%3A8000");
    c.shot_all(&name)
}

/// A DynamoDB table's page, one customer's items by the sort key: a NULL beside a missing attribute (a dash), numbers, a map,
/// sets and a boolean. Only the sort key's header can sort.
fn sweep_dynamodb_grid(c: &mut SweepCapture) -> Result<(), String> {
    use arrow_array::{ArrayRef, BooleanArray, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    c.settle();
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Dynamodb;
        saved.name = "DynamoDB shop".into();
        saved.uri = "dynamodb://ASIAEXAMPLEKEYID@eu-west-1".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
        // The rows without the attribute, as the driver's bitmap says them.
        let field = |name: &str, data_type: DataType, missing: &str| {
            let metadata = std::collections::HashMap::from([(engine_driver_api::MISSING_CELLS_METADATA.to_owned(), missing.to_owned())]);
            Field::new(name, data_type, true).with_metadata(if missing.is_empty() { Default::default() } else { metadata })
        };
        let schema = Schema::new(vec![
            field("customer", DataType::Utf8, ""),
            field("order", DataType::Utf8, ""),
            field("note", DataType::Utf8, "01"),
            field("total", DataType::Utf8, "04"),
            field("paid", DataType::Boolean, "02"),
            field("tags", DataType::Utf8, "02"),
            field("address", DataType::Utf8, "01"),
        ]);
        let text = |values: [Option<&str>; 3]| Arc::new(StringArray::from(values.to_vec())) as ArrayRef;
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![
                text([Some("ann"), Some("ann"), Some("ann")]),
                text([Some("3"), Some("2"), Some("1")]),
                text([None, Some("leave at the door"), None]),
                text([Some("12345678901234567890.5"), Some("99.99"), None]),
                Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)])),
                text([Some("[\"gift\",\"new\"]"), None, Some("[1,2,3]")]),
                text([None, Some("{\"city\":\"Da Nang\"}"), Some("{\"city\":\"Hue\",\"zip\":53000}")]),
            ],
        )
        .expect("a valid batch");
        let types = ["string", "decimal", "string", "decimal", "boolean", "set<string>", "map"];
        let columns = ["customer", "order", "note", "total", "paid", "tags", "address"]
            .into_iter()
            .zip(types)
            .enumerate()
            .map(|(at, (name, data_type))| engine_driver_api::sql::TableColumn { name: name.into(), data_type: data_type.into(), nullable: at > 1, primary_key: at < 2, ..Default::default() })
            .collect();
        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "eu-west-1".into();
            target.schema = Some("eu-west-1".into());
            target.collection = "orders".into();
            target.title = "orders".into();
            target.query_mode = Some(crate::query_mode::QueryMode::SqlTable);
            target.sql = "SELECT * FROM \"orders\"".into();
            target.table_where = "\"customer\" = 'ann'".into();
            target.applied_where = "\"customer\" = 'ann'".into();
            target.table_order_by = "\"order\" DESC".into();
            target.applied_order_by = "\"order\" DESC".into();
        }
        if let Some(runtime) = this.workspace.runtime_mut(tab) {
            runtime.structure_columns = columns;
        }
        // The column types travel beside the page, as the driver's reply gives them.
        let source = ArrowGridSource::new(vec![Arc::new(batch)]).with_driver_types(types.map(str::to_owned));
        this.set_active_grid(GridState::new(GridContentSource::Arrow(source)));
        this.reset_active_view();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

// ---- 0.1.24: Cassandra and ScyllaDB ----

/// The New Connection picker with the Cassandra or the ScyllaDB tile chosen (Docs/Cache/Search), or the form of one with a URL pasted (the
/// contact points in the host box, the datacenter, the consistency level, TLS with how far the certificate is checked, the request timeout).
fn sweep_v024_cassandra_dialog(c: &mut SweepCapture, tile: &str, form: bool) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile(tile, window, cx));
    c.settle();
    let name = c.name.clone();
    if !form {
        return c.shot_all(&name);
    }
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("cassandra://app:s3cret@cass1.example.com:9042,cass2.example.com:9042/shop?datacenter=dc1&consistency=quorum&request_timeout=20&tls=true&tls_verify=ca&ca_cert=%2Fetc%2Fssl%2Fcass-ca.pem");
    c.shot_all(&name)
}

/// A Cassandra cluster in the sidebar: the keyspaces under the connection (the server's own are there too), the groups of a keyspace
/// (tables, materialized views, types, functions) and the columns and the indexes of a table.
fn sweep_v024_cassandra_sidebar(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{database_child, object_child, object_group_id, schema_child, KindOfObject, LoadedChild, NavigatorState};
    c.settle();
    let (connection, database) = (uuid::Uuid::new_v4().to_string(), "shop");
    c.with_app(|this, _, cx| {
        let id = uuid::Uuid::parse_str(&connection).expect("a uuid");
        this.saved_connections.insert(
            0,
            SavedConnection { id, name: "Cassandra shop".into(), uri: "cassandra://app@cass1.example.com:9042,cass2.example.com:9042/shop?datacenter=dc1".into(), kind: ConnectionKind::Cassandra, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None },
        );
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.sync_sidebar_connections(cx);
        let load = |navigator: &mut NavigatorState, id: &NavigatorNodeId, children: Vec<LoadedChild>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.generation();
                navigator.apply_load(&request, generation, Ok(children));
            }
        };
        let root = NavigatorNodeId::Connection { connection: connection.clone() };
        load(&mut this.navigator, &root, ["analytics", "shop", "system", "system_auth", "system_schema"].iter().map(|name| database_child(&connection, name)).collect());
        let database_id = NavigatorNodeId::Database { connection: connection.clone(), database: database.into() };
        load(&mut this.navigator, &database_id, vec![schema_child(&connection, database, database)]);
        let schema = NavigatorNodeId::Schema { connection: connection.clone(), database: database.into(), schema: database.into() };
        this.navigator.toggle_expansion(&schema);
        let objects = |names: &[&str], kind| names.iter().map(|name| object_child(&connection, database, database, name, kind)).collect::<Vec<_>>();
        for (group, children) in [
            (ObjectGroup::Tables, objects(&["customers", "order_items", "orders"], KindOfObject::Table)),
            (ObjectGroup::MaterializedViews, objects(&["orders_by_customer"], KindOfObject::MaterializedView)),
        ] {
            load(&mut this.navigator, &object_group_id(&connection, database, database, group), children);
        }
        let orders = NavigatorNodeId::Object { connection: connection.clone(), database: database.into(), schema: database.into(), object: "orders".into() };
        this.navigator.toggle_expansion(&orders);
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The fixture's PostgreSQL connection made a Cassandra one (the kind decides what the grid, the editing and the menus do).
fn sweep_make_cassandra(c: &mut SweepCapture) {
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Cassandra;
        saved.name = "Cassandra shop".into();
        saved.uri = "cassandra://app@cass1.example.com:9042/shop".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    c.settle();
}

/// The result of a table of a keyspace as the Cassandra driver delivers it: the partition key and the clustering column first, a
/// collection and a user-defined type as JSON text labelled `(read-only)`, a timestamp as the UTC wall time labelled `(utc)`.
fn sweep_v024_cassandra_batch() -> arrow_array::RecordBatch {
    use arrow_array::{ArrayRef, Date32Array, Int32Array, RecordBatch, StringArray, TimestampMillisecondArray};
    use arrow_schema::{DataType, Field, Schema, TimeUnit};
    let native = |text: &str| std::collections::HashMap::from([(crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_owned(), text.to_owned())]);
    let field = |name: &str, data_type: DataType, label: &str| Field::new(name, data_type, true).with_metadata(native(label));
    let schema = Schema::new(vec![
        field("tenant", DataType::Int32, "int"),
        field("id", DataType::Int32, "int"),
        field("customer", DataType::Utf8, "text"),
        field("total", DataType::Utf8, "decimal"),
        field("tags", DataType::Utf8, "set<text> (read-only)"),
        field("home", DataType::Utf8, "address (read-only)"),
        field("seen", DataType::Timestamp(TimeUnit::Millisecond, None), "timestamp (utc)"),
        field("placed", DataType::Date32, "date"),
    ]);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int32Array::from(vec![1, 1, 1, 1, 1, 1])),
        Arc::new(Int32Array::from(vec![1, 2, 3, 4, 5, 6])),
        Arc::new(StringArray::from(vec!["Ann", "Bob", "Zoë Ünï", "Ann", "Dee", "Bob"])),
        Arc::new(StringArray::from(vec!["1234.50", "0.05", "99.99", "12.00", "7.25", "310.10"])),
        Arc::new(StringArray::from(vec![Some("[\"gift\",\"new\"]"), Some("[]"), None, Some("[\"new\"]"), None, Some("[\"gift\"]")])),
        Arc::new(StringArray::from(vec![Some("{\"street\":\"Main\",\"zip\":94000}"), None, None, Some("{\"street\":\"Oak\",\"zip\":10001}"), None, None])),
        Arc::new(TimestampMillisecondArray::from(vec![1_704_103_200_123, 1_704_189_600_000, 1_704_276_000_500, 1_704_362_400_000, 1_704_448_800_000, 1_704_535_200_000])),
        Arc::new(Date32Array::from(vec![19_723, 19_724, 19_730, 19_731, 19_740, 19_741])),
    ];
    RecordBatch::try_new(Arc::new(schema), columns).expect("a valid batch")
}

/// The rows of a table of a Cassandra keyspace in a grid: the key columns are marked, a collection and a user-defined type are read-only
/// text, a timestamp is the UTC time.
fn sweep_v024_cassandra_grid(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_cassandra(c);
    c.with_app(|this, _, cx| {
        let key = |name: &str, data_type: &str, primary_key: bool| engine_driver_api::sql::TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..Default::default() };
        let columns = vec![
            key("tenant", "int", true),
            key("id", "int", true),
            key("customer", "text", false),
            key("total", "decimal", false),
            key("tags", "set<text> (read-only)", false),
            key("home", "address (read-only)", false),
            key("seen", "timestamp (utc)", false),
            key("placed", "date", false),
        ];
        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "shop".into();
            target.schema = Some("shop".into());
            target.collection = "orders".into();
            target.title = "orders".into();
            target.query_mode = Some(crate::query_mode::QueryMode::SqlTable);
            target.sql = "SELECT * FROM \"shop\".\"orders\"".into();
        }
        if let Some(runtime) = this.workspace.runtime_mut(tab) {
            runtime.structure_columns = columns;
        }
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(sweep_v024_cassandra_batch())]))));
        this.reset_active_view();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The grid of a Cassandra table with a staged change, and the Apply dialog: it says the changes are written one statement at a time and not
/// undone as one.
fn sweep_v024_cassandra_editing(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_cassandra(c);
    c.settle();
    c.with_app(|this, window, cx| {
        let tab = this.active_id();
        this.confirm_apply_sql_changes(tab, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

// ---- 0.1.24: Elasticsearch and OpenSearch ----

/// The New Connection picker with the Elasticsearch or the OpenSearch tile chosen (Docs/Cache/Search), or the form of one with a URL pasted
/// (HTTPS, the certificate check or the CA file, the login, the path prefix, the system indices).
fn sweep_v024_search_dialog(c: &mut SweepCapture, tile: &str, form: bool) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile(tile, window, cx));
    c.settle();
    let name = c.name.clone();
    if !form {
        return c.shot_all(&name);
    }
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    if tile == "elasticsearch" {
        c.type_text("elasticsearch://elastic:s3cret@es1.example.com:9200/search?secure=true&ca_cert=%2Fetc%2Fssl%2Fes-ca.pem&system_indices=true");
    } else {
        c.type_text("opensearch://admin:s3cret@os1.example.com:9200?secure=true&tls_verify=false");
    }
    c.shot_all(&name)
}

/// An Elasticsearch cluster in the sidebar: the cluster is the one database, its groups are the indices (data streams too) and the aliases,
/// and an index shows its fields.
fn sweep_v024_search_sidebar(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{database_child, object_child, object_group_id, schema_child, KindOfObject, LoadedChild, NavigatorState};
    c.settle();
    let (connection, database) = (uuid::Uuid::new_v4().to_string(), "docker-cluster");
    c.with_app(|this, _, cx| {
        let id = uuid::Uuid::parse_str(&connection).expect("a uuid");
        this.saved_connections.insert(
            0,
            SavedConnection { id, name: "Elasticsearch shop".into(), uri: "elasticsearch://elastic@es1.example.com:9200?secure=true".into(), kind: ConnectionKind::Elasticsearch, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None },
        );
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.sync_sidebar_connections(cx);
        let load = |navigator: &mut NavigatorState, id: &NavigatorNodeId, children: Vec<LoadedChild>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.generation();
                navigator.apply_load(&request, generation, Ok(children));
            }
        };
        let root = NavigatorNodeId::Connection { connection: connection.clone() };
        load(&mut this.navigator, &root, vec![database_child(&connection, database)]);
        let database_id = NavigatorNodeId::Database { connection: connection.clone(), database: database.into() };
        load(&mut this.navigator, &database_id, vec![schema_child(&connection, database, database)]);
        let schema = NavigatorNodeId::Schema { connection: connection.clone(), database: database.into(), schema: database.into() };
        this.navigator.toggle_expansion(&schema);
        let objects = |names: &[&str], kind| names.iter().map(|name| object_child(&connection, database, database, name, kind)).collect::<Vec<_>>();
        for (group, children) in [
            (ObjectGroup::Tables, objects(&["customers", "logs-app", "orders", "products"], KindOfObject::Table)),
            (ObjectGroup::Views, objects(&["orders-current"], KindOfObject::View)),
        ] {
            load(&mut this.navigator, &object_group_id(&connection, database, database, group), children);
        }
        let orders = NavigatorNodeId::Object { connection: connection.clone(), database: database.into(), schema: database.into(), object: "orders".into() };
        this.navigator.toggle_expansion(&orders);
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The fixture's PostgreSQL connection made an Elasticsearch one (the kind decides what the grid, the editing and the menus do).
fn sweep_make_search(c: &mut SweepCapture) {
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Elasticsearch;
        saved.name = "Elasticsearch shop".into();
        saved.uri = "elasticsearch://elastic@es1.example.com:9200?secure=true".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    c.settle();
}

/// The hits of a search as the driver delivers them: `_id` and `_index` first, then the flattened fields of `_source`; a geo point and a
/// nested field are the server's text, a date is the UTC time.
fn sweep_v024_search_batch() -> arrow_array::RecordBatch {
    use arrow_array::{ArrayRef, Float64Array, Int32Array, RecordBatch, StringArray, TimestampMillisecondArray};
    use arrow_schema::{DataType, Field, Schema, TimeUnit};
    let native = |text: &str| std::collections::HashMap::from([(crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_owned(), text.to_owned())]);
    let field = |name: &str, data_type: DataType, label: &str| Field::new(name, data_type, true).with_metadata(native(label));
    let schema = Schema::new(vec![
        field("_id", DataType::Utf8, "keyword"),
        field("_index", DataType::Utf8, "keyword"),
        field("name", DataType::Utf8, "keyword"),
        field("qty", DataType::Int32, "integer"),
        field("price", DataType::Float64, "double"),
        field("seen", DataType::Timestamp(TimeUnit::Millisecond, None), "date (utc)"),
        field("loc", DataType::Utf8, "geo_point (read-only)"),
        field("parts", DataType::Utf8, "nested (read-only)"),
    ]);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from(vec!["d1", "d2", "d3", "d4", "d5", "d6"])),
        Arc::new(StringArray::from(vec!["orders"; 6])),
        Arc::new(StringArray::from(vec!["alpha", "beta", "gamma", "Zoë Ünï", "epsilon", "zeta"])),
        Arc::new(Int32Array::from(vec![1, 2, 3, 4, 5, 6])),
        Arc::new(Float64Array::from(vec![1.5, 2.5, 3.5, 4.5, 5.5, 6.5])),
        Arc::new(TimestampMillisecondArray::from(vec![1_704_103_200_123, 1_704_189_600_000, 1_704_276_000_500, 1_704_362_400_000, 1_704_448_800_000, 1_704_535_200_000])),
        Arc::new(StringArray::from(vec![Some("{\"lat\":41.12,\"lon\":-71.34}"), Some("{\"lat\":40.7,\"lon\":-74.0}"), None, Some("{\"lat\":48.85,\"lon\":2.35}"), None, None])),
        Arc::new(StringArray::from(vec![Some("[{\"a\":1}]"), Some("[]"), None, Some("[{\"a\":4},{\"a\":5}]"), None, None])),
    ];
    RecordBatch::try_new(Arc::new(schema), columns).expect("a valid batch")
}

/// The structure of the table, as the app reads it: `_id` first and the key, the mapping's types after it.
fn sweep_v024_search_structure() -> Vec<engine_driver_api::sql::TableColumn> {
    let column = |name: &str, data_type: &str, primary_key: bool| engine_driver_api::sql::TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..Default::default() };
    vec![
        column("_id", "keyword", true),
        column("name", "keyword", false),
        column("qty", "integer", false),
        column("price", "double", false),
        column("seen", "date", false),
        column("loc", "geo_point", false),
        column("parts", "nested", false),
    ]
}

/// The documents of an index in a grid: the `_id` is the key, a geo point and a nested field are read-only text, a date is the UTC time.
fn sweep_v024_search_grid(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_search(c);
    c.with_app(|this, _, cx| {
        let columns = sweep_v024_search_structure();
        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "docker-cluster".into();
            target.schema = Some("docker-cluster".into());
            target.collection = "orders".into();
            target.title = "orders".into();
            target.query_mode = Some(crate::query_mode::QueryMode::SqlTable);
            target.sql = "SELECT * FROM \"orders\"".into();
            target.table_where = "qty:>1".into();
            target.applied_where = "qty:>1".into();
        }
        if let Some(runtime) = this.workspace.runtime_mut(tab) {
            runtime.structure_columns = columns;
        }
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(sweep_v024_search_batch())]))));
        this.reset_active_view();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The Apply dialog of an index with staged changes: the changes are checked first and written by one `_bulk` request, which is not atomic.
fn sweep_v024_search_editing(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_search(c);
    c.settle();
    c.with_app(|this, window, cx| {
        let tab = this.active_id();
        this.confirm_apply_sql_changes(tab, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A console request in the editor and its result: a search whose hits are rows (`_id` and `_index` first).
fn sweep_v024_search_console(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_search(c);
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "docker-cluster".into();
            target.sql = "GET orders/_search\n{\n  \"query\": {\"query_string\": {\"query\": \"qty:>1\"}},\n  \"sort\": [{\"qty\": {\"order\": \"desc\"}}]\n}".into();
        }
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(sweep_v024_search_batch())]))));
        this.reset_active_view();
        cx.notify();
    });
    let editor = sweep_v018_query_editor(c)?;
    c.with_app(|_, window, cx| editor.update(cx, |state, cx| state.set_value("GET orders/_search\n{\n  \"query\": {\"query_string\": {\"query\": \"qty:>1\"}},\n  \"sort\": [{\"qty\": {\"order\": \"desc\"}}]\n}", window, cx)));
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

// ---- 0.1.24: Apache Kafka ----

/// The New Connection picker with the Apache Kafka tile chosen (Message queues), or its form with a URL pasted (bootstrap servers, SASL,
/// TLS with a CA file and a client certificate, the internal topics).
fn sweep_v025_kafka_dialog(c: &mut SweepCapture, form: bool) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile("kafka", window, cx));
    c.settle();
    let name = c.name.clone();
    if !form {
        return c.shot_all(&name);
    }
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("kafka://ops:s3cret@broker1.example.com:9092,broker2.example.com:9092/?sasl=scram-sha-512&tls=true&ca_cert=%2Fetc%2Fssl%2Fkafka-ca.pem&client_cert=%2Fetc%2Fssl%2Fclient.pem&client_key=%2Fetc%2Fssl%2Fclient.key&show_internal=true");
    c.shot_all(&name)
}

/// A Kafka cluster in the sidebar: the cluster is the one database, its schemas are the topics, the consumer groups and the brokers.
fn sweep_v025_kafka_sidebar(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{database_child, object_child, schema_child, KindOfObject, LoadedChild, NavigatorState};
    c.settle();
    let (connection, database) = (uuid::Uuid::new_v4().to_string(), "cluster");
    c.with_app(|this, _, cx| {
        let id = uuid::Uuid::parse_str(&connection).expect("a uuid");
        this.saved_connections.insert(
            0,
            SavedConnection { id, name: "Kafka orders".into(), uri: "kafka://ops@broker1.example.com:9092?sasl=scram-sha-512&tls=true".into(), kind: ConnectionKind::Kafka, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None },
        );
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.sync_sidebar_connections(cx);
        let load = |navigator: &mut NavigatorState, id: &NavigatorNodeId, children: Vec<LoadedChild>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.generation();
                navigator.apply_load(&request, generation, Ok(children));
            }
        };
        let root = NavigatorNodeId::Connection { connection: connection.clone() };
        load(&mut this.navigator, &root, vec![database_child(&connection, database)]);
        let database_id = NavigatorNodeId::Database { connection: connection.clone(), database: database.into() };
        load(&mut this.navigator, &database_id, ["topics", "groups", "brokers"].iter().map(|schema| schema_child(&connection, database, schema)).collect());
        for (schema, names) in [("topics", vec!["orders", "payments", "shipments"]), ("groups", vec!["billing", "search-indexer"])] {
            let schema_id = NavigatorNodeId::Schema { connection: connection.clone(), database: database.into(), schema: schema.into() };
            // The schema has one group, which has no row: opening the schema loads its objects.
            let request = this.navigator.toggle_expansion(&schema_id).request.expect("the objects load with the schema");
            let objects = names.iter().map(|name| object_child(&connection, database, schema, name, KindOfObject::Table)).collect::<Vec<_>>();
            let generation = this.navigator.generation();
            this.navigator.apply_load(&request, generation, Ok(objects));
        }
        let orders = NavigatorNodeId::Object { connection: connection.clone(), database: database.into(), schema: "topics".into(), object: "orders".into() };
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The fixture's PostgreSQL connection made a Kafka one (the kind decides what the grid, the editing and the menus do).
fn sweep_make_kafka(c: &mut SweepCapture) {
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Kafka;
        saved.name = "Kafka orders".into();
        saved.uri = "kafka://ops@broker1.example.com:9092?sasl=scram-sha-512&tls=true".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
    });
    c.settle();
}

/// The messages of a topic as the driver delivers them, newest first: the partition, the offset, the time, the key, the value (JSON, plain
/// text or base64) and the headers.
fn sweep_v025_kafka_batch() -> arrow_array::RecordBatch {
    use arrow_array::{ArrayRef, Int32Array, Int64Array, RecordBatch, StringArray, TimestampMillisecondArray};
    use arrow_schema::{DataType, Field, Schema, TimeUnit};
    let schema = Schema::new(vec![
        Field::new("partition", DataType::Int32, true),
        Field::new("offset", DataType::Int64, true),
        Field::new("timestamp", DataType::Timestamp(TimeUnit::Millisecond, None), true),
        Field::new("key", DataType::Utf8, true),
        Field::new("value", DataType::Utf8, true),
        Field::new("headers", DataType::Utf8, true),
    ]);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int32Array::from(vec![2, 0, 1, 2, 0, 1])),
        Arc::new(Int64Array::from(vec![10_482, 10_481, 10_480, 10_479, 10_478, 10_477])),
        Arc::new(TimestampMillisecondArray::from(vec![1_704_103_205_123, 1_704_103_204_900, 1_704_103_204_100, 1_704_103_203_000, 1_704_103_202_500, 1_704_103_201_000])),
        Arc::new(StringArray::from(vec![Some("order-8841"), Some("order-8840"), Some("order-8839"), None, Some("order-8837"), Some("order-8836")])),
        Arc::new(StringArray::from(vec![
            Some("{\"id\": 8841, \"status\": \"paid\", \"total\": 129.9}"),
            Some("{\"id\": 8840, \"status\": \"new\", \"total\": 15.0}"),
            Some("cancelled by the customer"),
            Some("//4A"),
            None,
            Some("{\"id\": 8836, \"status\": \"paid\", \"total\": 42.0}"),
        ])),
        Arc::new(StringArray::from(vec![Some("{\"trace\":\"a1b2\"}"), Some("{\"trace\":\"c3d4\"}"), None, None, None, Some("{\"trace\":\"e5f6\"}")])),
    ];
    RecordBatch::try_new(Arc::new(schema), columns).expect("a valid batch")
}

/// The messages of a topic in a grid, with the filter and the start position boxes of its tab.
fn sweep_v025_kafka_messages(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_kafka(c);
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "cluster".into();
            target.schema = Some("topics".into());
            target.collection = "orders".into();
            target.title = "orders".into();
            target.query_mode = Some(crate::query_mode::QueryMode::SqlTable);
            target.sql = "CONSUME orders".into();
            target.table_where = "order-88".into();
            target.applied_where = "order-88".into();
            target.table_order_by = "PARTITION 0 FROM OLDEST".into();
            target.applied_order_by = "PARTITION 0 FROM OLDEST".into();
        }
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(sweep_v025_kafka_batch())]))));
        this.reset_active_view();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A command in the editor and its result: the same messages from a hand-written `CONSUME`.
fn sweep_v025_kafka_command(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_kafka(c);
    let text = "CONSUME orders FROM OFFSET 10477 PARTITION 1 FILTER 'order'";
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "cluster".into();
            target.sql = text.into();
        }
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(sweep_v025_kafka_batch())]))));
        this.reset_active_view();
        cx.notify();
    });
    let editor = sweep_v018_query_editor(c)?;
    c.with_app(|_, window, cx| editor.update(cx, |state, cx| state.set_value(text, window, cx)));
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A Spanner shop for posts and the site: its tree beside a full page of orders, and the menu of several selected rows.
fn sweep_showcase_spanner(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{database_child, object_child, object_group_id, schema_child, KindOfObject, LoadedChild, NavigatorState};
    use arrow_array::{ArrayRef, BooleanArray, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    c.settle();
    c.with_app(|this, _, cx| {
        for saved in this.saved_connections.iter_mut() {
            if saved.matches_id(crate::ui_fixture::POSTGRES_ID) {
                saved.kind = ConnectionKind::Spanner;
                saved.uri = "spanner://shop-example/main-instance/orders-db".into();
            }
            saved.name = match saved.kind {
                ConnectionKind::Spanner => "Spanner shop",
                ConnectionKind::Mongodb => "Carts",
                _ => "Local",
            }
            .into();
        }
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.sync_sidebar_connections(cx);
        let load = |navigator: &mut NavigatorState, id: &NavigatorNodeId, children: Vec<LoadedChild>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.generation();
                navigator.apply_load(&request, generation, Ok(children));
            }
        };
        let (connection, database) = (crate::ui_fixture::POSTGRES_ID.to_string(), "orders-db");
        load(&mut this.navigator, &NavigatorNodeId::Connection { connection: connection.clone() }, vec![database_child(&connection, database)]);
        let mut default_schema = schema_child(&connection, database, "");
        default_schema.label = "(default)".into();
        let database_id = NavigatorNodeId::Database { connection: connection.clone(), database: database.into() };
        load(&mut this.navigator, &database_id, vec![default_schema, schema_child(&connection, database, "reporting")]);
        this.navigator.toggle_expansion(&NavigatorNodeId::Schema { connection: connection.clone(), database: database.into(), schema: String::new() });
        for (group, names, kind) in [
            (ObjectGroup::Tables, &["Addresses", "Carriers", "Customers", "Inventory", "OrderItems", "Orders", "Payments", "Products", "Refunds", "Shipments", "Warehouses"][..], KindOfObject::Table),
            (ObjectGroup::Views, &["DailyRevenue", "LateShipments", "OpenOrders", "TopCustomers"][..], KindOfObject::View),
        ] {
            let children = names.iter().map(|name| object_child(&connection, database, "", name, kind)).collect();
            load(&mut this.navigator, &object_group_id(&connection, database, "", group), children);
        }
        let orders = NavigatorNodeId::Object { connection: connection.clone(), database: database.into(), schema: String::new(), object: "Orders".into() };
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();

        let names = ["OrderId", "Customer", "City", "Status", "Total", "Paid", "Tags", "Details", "UpdatedAt"];
        let types = ["INT64", "STRING(100)", "STRING(60)", "STRING(20)", "NUMERIC", "BOOL", "ARRAY<STRING(MAX)>", "JSON", "TIMESTAMP"];
        let people = ["Ann O'Brien", "Ben Hoang", "Carla Rossi", "Dmitri Brooks", "Grace Chen", "Isla Tanaka", "Jonas Fischer", "Kira Laurent", "Leon Weber", "Mia Garcia", "Noah Moreau"];
        let cities = ["Dublin", "Da Nang", "Milan", "Boston", "Singapore", "Osaka", "Berlin"];
        let states = ["paid", "packed", "shipped", "delivered", "refunded"];
        let tags = ["[\"gift\"]", "[\"new\",\"web\"]", "[]", "[\"vip\",\"app\"]"];
        let text = |value: &dyn Fn(usize) -> String| Arc::new(StringArray::from((0..40).map(value).collect::<Vec<_>>())) as ArrayRef;
        let schema = Schema::new(
            names.iter().map(|name| Field::new(*name, if *name == "Paid" { DataType::Boolean } else { DataType::Utf8 }, true)).collect::<Vec<_>>(),
        );
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![
                text(&|row| (4_820 - row).to_string()),
                text(&|row| people[row * 7 % people.len()].to_owned()),
                text(&|row| cities[row * 3 % cities.len()].to_owned()),
                text(&|row| states[row * 4 % states.len()].to_owned()),
                text(&|row| format!("{}.{:02}", 18 + row * 137 % 460, row * 29 % 100)),
                Arc::new(BooleanArray::from((0..40).map(|row| row % 6 != 4).collect::<Vec<_>>())),
                text(&|row| tags[row * 3 % tags.len()].to_owned()),
                text(&|row| format!("{{\"items\":{},\"express\":{}}}", 1 + row * 5 % 7, row % 3 == 0)),
                text(&|row| format!("2026-12-2{}T{:02}:{:02}:09Z", 5 - row / 9, 23 - row % 9 * 2, row * 17 % 60)),
            ],
        )
        .expect("a valid batch");
        let columns = names
            .into_iter()
            .zip(types)
            .enumerate()
            .map(|(at, (name, data_type))| engine_driver_api::sql::TableColumn {
                name: name.into(),
                data_type: data_type.into(),
                nullable: at > 0,
                primary_key: at == 0,
                is_generated: Some(false),
                auto_increment: Some(at == 0),
                ..Default::default()
            })
            .collect();
        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "orders-db".into();
            target.schema = None;
            target.collection = "Orders".into();
            target.title = "Orders".into();
            target.query_mode = Some(crate::query_mode::QueryMode::SqlTable);
            target.sql = "SELECT * FROM `Orders`".into();
        }
        if let Some(runtime) = this.workspace.runtime_mut(tab) {
            runtime.structure_columns = columns;
        }
        let source = ArrowGridSource::new(vec![Arc::new(batch)]).with_driver_types(types.map(str::to_owned));
        this.set_active_grid(GridState::new(GridContentSource::Arrow(source)));
        this.reset_active_view();
        cx.notify();
    });
    c.settle();
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        let last = crate::grid::CellPosition { row: 11, column: this.display_column_count(tab) - 1 };
        let mut selection = this.view(tab).grid_ui.selection.borrow_mut();
        selection.select(crate::grid::CellPosition { row: 6, column: 0 });
        selection.extend_to(last);
        drop(selection);
        cx.notify();
    });
    c.settle();
    sweep_right_click_cell(c, &[430.0])?;
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A workspace in daily use with a Kafka topic open: the picture of a release post (every name and value is made up).
fn sweep_showcase_kafka(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{database_child, object_child, schema_child, KindOfObject, LoadedChild, NavigatorNodeId, NavigatorState};
    use arrow_array::{ArrayRef, Int32Array, Int64Array, RecordBatch, StringArray, TimestampMillisecondArray};
    use arrow_schema::{DataType, Field, Schema, TimeUnit};
    sweep_make_kafka(c);
    c.with_app(|this, _, cx| {
        for saved in this.saved_connections.iter_mut() {
            saved.name = match saved.kind {
                ConnectionKind::Kafka => "Events",
                ConnectionKind::Mongodb => "Carts",
                _ => "Local",
            }
            .into();
        }
        let id = uuid::Uuid::new_v4();
        this.saved_connections.push(SavedConnection {
            id,
            name: "Edge bus".into(),
            uri: "nats://ops@nats1.example.com:4222".into(),
            kind: ConnectionKind::Nats,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        });
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.sync_sidebar_connections(cx);
        let load = |navigator: &mut NavigatorState, id: &NavigatorNodeId, children: Vec<LoadedChild>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.generation();
                navigator.apply_load(&request, generation, Ok(children));
            }
        };
        let mut tree = |connection: String, database: &str, schemas: &[(&str, &[&str])]| {
            load(&mut this.navigator, &NavigatorNodeId::Connection { connection: connection.clone() }, vec![database_child(&connection, database)]);
            let database_id = NavigatorNodeId::Database { connection: connection.clone(), database: database.into() };
            load(&mut this.navigator, &database_id, schemas.iter().map(|(schema, _)| schema_child(&connection, database, schema)).collect());
            for (schema, names) in schemas.iter().filter(|(_, names)| !names.is_empty()) {
                let schema_id = NavigatorNodeId::Schema { connection: connection.clone(), database: database.into(), schema: (*schema).into() };
                let objects = names.iter().map(|name| object_child(&connection, database, schema, name, KindOfObject::Table)).collect::<Vec<_>>();
                load(&mut this.navigator, &schema_id, objects);
            }
        };
        let events = crate::ui_fixture::POSTGRES_ID.to_string();
        tree(
            events.clone(),
            "cluster",
            &[
                ("topics", &["inventory", "orders", "payments", "returns", "shipments"]),
                ("groups", &["billing", "search-indexer", "warehouse"]),
                ("brokers", &[]),
            ],
        );
        let bus = id.to_string();
        this.navigator.enable_provider(&bus);
        let node = |id: String, kind: &str, label: &str, subtitle: &str, has_children: bool, payload: serde_json::Value| engine_driver_api::NavigatorNode {
            id,
            kind: kind.into(),
            label: label.into(),
            subtitle: Some(subtitle.to_owned()),
            icon: None,
            has_children,
            payload,
            actions: Vec::new(),
        };
        let provide = |navigator: &mut NavigatorState, id: &NavigatorNodeId, nodes: Vec<engine_driver_api::NavigatorNode>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.load_generation(&request).expect("the load has a generation");
                navigator.apply_provider_page(&request, generation, Ok(engine_driver_api::NavigatorPage { nodes, next_cursor: None }));
            }
        };
        let root = NavigatorNodeId::Connection { connection: bus };
        let groups = [("streams", "Streams", "2"), ("kv", "Key-Value", "2"), ("objects", "Object Stores", "1")];
        let nodes = groups.iter().map(|(group, label, count)| node(format!("group:{group}"), "nats_group", label, count, true, serde_json::json!({"group": group})));
        provide(&mut this.navigator, &root, nodes.collect());
        for (group, kind, names) in [
            ("streams", "nats_stream", [("devices", "18,204 msgs, 3.1 MB"), ("telemetry", "96,310 msgs, 22.4 MB")]),
            ("kv", "nats_kv", [("config", "14 values, 2.1 KB"), ("sessions", "320 values, 41.0 KB")]),
        ] {
            let nodes = names.iter().map(|(name, subtitle)| node(format!("{group}:{name}"), kind, name, subtitle, false, serde_json::json!({"group": group, "name": name})));
            provide(&mut this.navigator, &crate::navigator::provider_child_id(&root, &format!("group:{group}")), nodes.collect());
        }
        let orders = NavigatorNodeId::Object { connection: events, database: "cluster".into(), schema: "topics".into(), object: "orders".into() };
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();

        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "cluster".into();
            target.schema = Some("topics".into());
            target.collection = "orders".into();
            target.title = "orders".into();
            target.query_mode = Some(crate::query_mode::QueryMode::SqlTable);
            target.sql = "CONSUME orders".into();
        }
        const ROWS: i64 = 50;
        let status = ["paid", "new", "shipped", "paid", "cancelled", "delivered"];
        let country = ["DE", "FR", "BR", "JP", "US", "NL", "GB"];
        let schema = Schema::new(vec![
            Field::new("partition", DataType::Int32, true),
            Field::new("offset", DataType::Int64, true),
            Field::new("timestamp", DataType::Timestamp(TimeUnit::Millisecond, None), true),
            Field::new("key", DataType::Utf8, true),
            Field::new("value", DataType::Utf8, true),
            Field::new("headers", DataType::Utf8, true),
        ]);
        let value = |row: i64| {
            let at = row as usize;
            let total = 1_990 + (row * 7_919) % 48_000;
            format!(r#"{{"id":{},"status":"{}","country":"{}","total":{}.{:02}}}"#, 88_410 - row, status[at * 5 % 6], country[at * 3 % 7], total / 100, total % 100)
        };
        let columns: Vec<ArrayRef> = vec![
            Arc::new(Int32Array::from_iter_values((0..ROWS).map(|row| ((row * 2 + row / 4) % 3) as i32))),
            Arc::new(Int64Array::from_iter_values((0..ROWS).map(|row| 1_048_213 - row))),
            Arc::new(TimestampMillisecondArray::from_iter_values((0..ROWS).map(|row| 1_797_934_512_418 - row * 1_373))),
            Arc::new(StringArray::from_iter_values((0..ROWS).map(|row| format!("order-{}", 88_410 - row)))),
            Arc::new(StringArray::from_iter_values((0..ROWS).map(value))),
            Arc::new(StringArray::from_iter_values((0..ROWS).map(|row| format!(r#"{{"trace":"{:06x}"}}"#, 0xa1b2c3 ^ (row * 74_093))))),
        ];
        let batch = RecordBatch::try_new(Arc::new(schema), columns).expect("batch");
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(batch)]))));
        this.reset_active_view();
        let layout = &mut this.av_mut().grid_ui.layout;
        for (column, width) in [90.0, 100.0, 190.0, 120.0, 420.0, 150.0].into_iter().enumerate() {
            layout.set_width(column, width);
        }
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

// ---- 0.1.24: NATS ----

/// The New Connection picker with the NATS tile chosen (Message queues), or the form of one with a URL pasted (servers, TLS, the login).
fn sweep_v025_nats_dialog(c: &mut SweepCapture, form: bool) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile("nats", window, cx));
    c.settle();
    let name = c.name.clone();
    if !form {
        return c.shot_all(&name);
    }
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("nats://alice:s3cret@nats1.example.com:4222?servers=nats2.example.com:4222,nats3.example.com:4222&secure=true&ca_cert=%2Fetc%2Fssl%2Fnats-ca.pem");
    c.shot_all(&name)
}

/// A NATS server in the sidebar: the Streams, Key-Value and Object Stores groups (each with its count) and the server.
fn sweep_v025_nats_sidebar(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::NavigatorNodeId;
    c.settle();
    let connection = uuid::Uuid::new_v4().to_string();
    c.with_app(|this, _, cx| {
        let id = uuid::Uuid::parse_str(&connection).expect("a uuid");
        this.saved_connections.insert(
            0,
            SavedConnection { id, name: "NATS shop".into(), uri: "nats://alice@nats1.example.com:4222".into(), kind: ConnectionKind::Nats, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None },
        );
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.navigator.enable_provider(&connection);
        let node = |id: &str, kind: &str, label: &str, subtitle: Option<&str>, has_children: bool, payload: serde_json::Value| engine_driver_api::NavigatorNode {
            id: id.into(),
            kind: kind.into(),
            label: label.into(),
            subtitle: subtitle.map(str::to_owned),
            icon: None,
            has_children,
            payload,
            actions: if has_children { Vec::new() } else { vec!["open".into()] },
        };
        // What the driver lists under a node, applied as the app applies a provider's page (that is what records each node's kind).
        let load = |navigator: &mut crate::navigator::NavigatorState, id: &NavigatorNodeId, nodes: Vec<engine_driver_api::NavigatorNode>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.load_generation(&request).expect("the load has a generation");
                navigator.apply_provider_page(&request, generation, Ok(engine_driver_api::NavigatorPage { nodes, next_cursor: None }));
            }
        };
        let root = NavigatorNodeId::Connection { connection: connection.clone() };
        let groups: Vec<_> = [("streams", "Streams", "3"), ("kv", "Key-Value", "2"), ("objects", "Object Stores", "1")]
            .iter()
            .map(|(group, label, count)| node(&format!("group:{group}"), "nats_group", label, Some(count), true, serde_json::json!({"group": group})))
            .chain([node("group:server", "nats_server", "Server", None, false, serde_json::json!({"group": "server"}))])
            .collect();
        let group_ids: Vec<_> = groups.iter().map(|group| crate::navigator::provider_child_id(&root, &group.id)).collect();
        load(&mut this.navigator, &root, groups);
        let streams: Vec<_> = [("orders", "1,204 msgs, 312.0 KB"), ("payments", "88 msgs, 20.1 KB"), ("audit", "9,310 msgs, 2.4 MB")]
            .iter()
            .map(|(name, subtitle)| node(&format!("stream:{name}"), "nats_stream", name, Some(subtitle), false, serde_json::json!({"group": "streams", "name": name})))
            .collect();
        load(&mut this.navigator, &group_ids[0], streams);
        let buckets: Vec<_> = [("cfg", "14 values, 2.1 KB"), ("sessions", "320 values, 41.0 KB")]
            .iter()
            .map(|(name, subtitle)| node(&format!("kv:{name}"), "nats_kv", name, Some(subtitle), false, serde_json::json!({"group": "kv", "name": name})))
            .collect();
        load(&mut this.navigator, &group_ids[1], buckets);
        let selected = crate::navigator::provider_child_id(&group_ids[0], "stream:orders");
        this.navigator.select_visible(&selected, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        this.sync_sidebar_connections(cx);
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// What a NATS tab of the sweep reads: a stream's newest messages, a bucket's keys and the messages of a live subscription.
struct SweepNats(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl crate::app::nats::session::NatsApi for SweepNats {
    fn query(&mut self, kind: &str, _object: Option<&str>, _payload: serde_json::Value, _limit: u64) -> Result<crate::app::nats::session::Reply, crate::sql_account::catalog::ReadError> {
        use crate::app::nats::session::{test_batch, Reply};
        let time = |n: u64| (1_704_103_200_000_000 + n * 1_300_000).to_string();
        let (batch, truncated) = match kind {
            "nats.messages" => {
                let message = |seq: u64, subject: &str, format: &str, headers: &str, data: &str| vec![seq.to_string(), subject.into(), data.into(), time(seq), data.len().to_string(), "false".into(), format.into(), headers.into()];
                let rows = vec![
                    message(1201, "orders.created", "json", "{\"Nats-Msg-Id\":\"a91\"}", "{\"id\":1201,\"customer\":\"Zoë Ünï\",\"items\":[{\"sku\":\"A-1\",\"qty\":2}],\"total\":41.5}"),
                    message(1202, "orders.paid", "json", "", "{\"id\":1201,\"method\":\"card\"}"),
                    message(1203, "orders.created", "json", "", "{\"id\":1203,\"customer\":\"Bob\",\"items\":[],\"total\":0}"),
                    message(1204, "orders.cancelled", "text", "", "customer changed their mind\nsee ticket 88"),
                    message(1205, "orders.created", "base64", "", "//4AAQID"),
                    message(1206, "orders.shipped", "json", "{\"Carrier\":\"dhl\"}", "{\"id\":1201,\"tracking\":\"JD014600006\"}"),
                ];
                (test_batch(&[("seq", 'i'), ("subject", 's'), ("data", 's'), ("time", 't'), ("size", 'i'), ("truncated", 'b'), ("format", 's'), ("headers", 's')], &rows), true)
            }
            "nats.kv_keys" => {
                let key = |name: &str, value: &str, revision: u64| vec![name.into(), value.into(), revision.to_string(), time(revision), "PUT".into(), value.len().to_string(), "false".into(), "text".into()];
                let rows = vec![key("app.name", "tablex", 4), key("app.theme", "dark", 9), key("feature.beta", "true", 12), key("limits.rate", "{\"per_minute\":600}", 15)];
                (test_batch(&[("key", 's'), ("value", 's'), ("revision", 'i'), ("created", 't'), ("operation", 's'), ("size", 'i'), ("truncated", 'b'), ("format", 's')], &rows), false)
            }
            "nats.subscribe" => {
                // The first poll delivers the messages, the next ones are empty.
                let rows = if self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    Vec::new()
                } else {
                    (1..=7u64)
                        .map(|n| {
                            let subject = ["orders.created", "orders.paid", "orders.shipped"][(n % 3) as usize];
                            let data = format!("{{\"id\":{},\"event\":\"{}\"}}", 1200 + n, subject);
                            vec![n.to_string(), time(n), subject.into(), "orders.*".into(), String::new(), String::new(), data.len().to_string(), "json".into(), data, "false".into(), "0".into()]
                        })
                        .collect()
                };
                (test_batch(&[("seq", 'i'), ("received", 't'), ("subject", 's'), ("pattern", 's'), ("reply", 's'), ("headers", 's'), ("size", 'i'), ("format", 's'), ("data", 's'), ("truncated", 'b'), ("dropped", 'i')], &rows), false)
            }
            _ => (test_batch(&[("name", 's')], &[]), false),
        };
        Ok(Reply { batch, truncated, total: None })
    }

    fn mutate(&mut self, _kind: &str, _object: Option<&str>, _payload: serde_json::Value) -> Result<crate::app::nats::session::Changed, crate::sql_account::catalog::ReadError> {
        Ok(crate::app::nats::session::Changed { affected: 1, partial: None })
    }
}

/// The fixture's PostgreSQL connection made a NATS one, answered by [`SweepNats`].
fn sweep_make_nats(c: &mut SweepCapture) {
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Nats;
        saved.name = "NATS shop".into();
        saved.uri = "nats://alice@nats1.example.com:4222".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
        let polled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        this.nats_injected = Some(std::sync::Arc::new(move || -> Box<dyn crate::app::nats::session::NatsApi> { Box::new(SweepNats(polled.clone())) }) as std::sync::Arc<crate::app::nats::session::Injected>);
        // Open: a tab of a connection that is not open is refused.
        if let Some(attempt) = this.sessions.begin_connect(crate::ui_fixture::POSTGRES_ID) {
            this.sessions.finish_connect(crate::ui_fixture::POSTGRES_ID, attempt, Ok(()));
        }
    });
    c.settle();
}

/// An error when the tab shown is not a NATS one: the picture would be of whatever was open before.
fn sweep_nats_tab_shown(c: &mut SweepCapture) -> Result<(), String> {
    match c.with_app(|this, _, _| this.nats_tabs.contains_key(&this.active_id())) {
        true => Ok(()),
        false => Err(format!("{}: no NATS tab opened", c.name)),
    }
}

/// A tab of the fixture's connection (made a NATS one), opened the way a click on its row opens it, once its read is answered.
fn sweep_nats_tab(c: &mut SweepCapture, target: crate::app::nats::Target, select_row: bool) -> Result<(), String> {
    sweep_make_nats(c);
    c.with_app(|this, window, cx| this.open_nats(crate::ui_fixture::POSTGRES_ID, target, window, cx));
    sweep_nats_tab_shown(c)?;
    for _ in 0..10 {
        c.settle();
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    c.settle();
    if select_row {
        // Outside the app's update: selecting reads the app for the session.
        if let Some(crate::app::nats::NatsTab::Browse(view)) = c.with_app(|this, _, _| this.nats_tabs.get(&this.active_id()).cloned()) {
            c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.select_for_sweep(1, cx))).expect("the window is open");
        }
        c.settle();
    }
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

fn sweep_v025_nats_messages(c: &mut SweepCapture) -> Result<(), String> {
    sweep_nats_tab(c, crate::app::nats::Target::Stream("orders".into()), true)
}

fn sweep_v025_nats_keys(c: &mut SweepCapture) -> Result<(), String> {
    sweep_nats_tab(c, crate::app::nats::Target::Bucket("cfg".into()), true)
}

/// The live subscription tab: one subscription (a wildcard) and the messages it received.
fn sweep_v025_nats_subscribe(c: &mut SweepCapture) -> Result<(), String> {
    sweep_make_nats(c);
    c.with_app(|this, window, cx| this.open_nats_subscribe(crate::ui_fixture::POSTGRES_ID, window, cx));
    c.settle();
    sweep_nats_tab_shown(c)?;
    // On the view outside the app's own update: subscribing reads the app (for the session), which must not be mid-update.
    if let Some(crate::app::nats::NatsTab::Subscribe(view)) = c.with_app(|this, _, _| this.nats_tabs.get(&this.active_id()).cloned()) {
        c.cx.update_window(c.handle, |_, window, app| view.update(app, |view, cx| view.subscribe_for_sweep("orders.*", window, cx))).expect("the window is open");
    }
    for _ in 0..10 {
        c.settle();
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    c.settle();
    if let Some(crate::app::nats::NatsTab::Subscribe(view)) = c.with_app(|this, _, _| this.nats_tabs.get(&this.active_id()).cloned()) {
        c.cx.update_window(c.handle, |_, _, app| view.update(app, |view, cx| view.select_for_sweep(3, cx))).expect("the window is open");
    }
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

// ---- Cloud Spanner ----

/// The New Connection picker with Cloud Spanner chosen, its empty form, and the form filled from a pasted address: with the
/// gcloud login, with a service account key file (only its path is kept) against an emulator.
fn sweep_connection_spanner(c: &mut SweepCapture) -> Result<(), String> {
    let inputs = c.with_app(|this, _, _| this.connection_ui.last_inputs.clone()).ok_or("the connection dialog is not open")?;
    c.with_app(|_, window, cx| inputs.pick_tile("cloud-spanner", window, cx));
    c.settle();
    let name = c.name.clone();
    c.shot_all(&format!("{name}-picker"))?;
    c.with_app(|_, window, cx| inputs.set_step(crate::connection_dialog::ConnectionDialogStep::Config, window, cx));
    c.settle();
    c.shot_all(&format!("{name}-empty"))?;
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("spanner://shop-example/main-instance/orders-db");
    c.shot_all(&name)?;
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.set_value("", window, cx)));
    c.with_app(|_, window, cx| inputs.uri.update(cx, |state, cx| state.focus(window, cx)));
    c.settle();
    c.type_text("spanner://shop-example/main-instance/orders-db?credentials=%2Fhome%2Fdev%2Fkeys%2Fspanner-example.json&endpoint=http%3A%2F%2Flocalhost%3A9020");
    c.shot_all(&format!("{name}-key-file"))
}

/// A GoogleSQL database in the sidebar: the default schema (which has no name) and a named one, the groups of a schema and the
/// folders of a table.
fn sweep_spanner_sidebar(c: &mut SweepCapture) -> Result<(), String> {
    use crate::connections::ConnectionKind;
    use crate::navigator::{database_child, object_child, object_group_id, schema_child, KindOfObject, LoadedChild, NavigatorState};
    c.settle();
    let (connection, database) = (uuid::Uuid::new_v4().to_string(), "orders-db");
    c.with_app(|this, _, cx| {
        let id = uuid::Uuid::parse_str(&connection).expect("a uuid");
        this.saved_connections.insert(
            0,
            SavedConnection { id, name: "Spanner shop".into(), uri: "spanner://shop-example/main-instance/orders-db".into(), kind: ConnectionKind::Spanner, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None },
        );
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.collapse_all();
        this.sync_sidebar_connections(cx);
        let load = |navigator: &mut NavigatorState, id: &NavigatorNodeId, children: Vec<LoadedChild>| {
            if let Some(request) = navigator.toggle_expansion(id).request {
                let generation = navigator.generation();
                navigator.apply_load(&request, generation, Ok(children));
            }
        };
        let root = NavigatorNodeId::Connection { connection: connection.clone() };
        load(&mut this.navigator, &root, vec![database_child(&connection, database)]);
        let database_id = NavigatorNodeId::Database { connection: connection.clone(), database: database.into() };
        let mut default_schema = schema_child(&connection, database, "");
        default_schema.label = "(default)".into();
        load(&mut this.navigator, &database_id, vec![default_schema, schema_child(&connection, database, "reporting")]);
        let schema = NavigatorNodeId::Schema { connection: connection.clone(), database: database.into(), schema: String::new() };
        this.navigator.toggle_expansion(&schema);
        let objects = |names: &[&str], kind| names.iter().map(|name| object_child(&connection, database, "", name, kind)).collect::<Vec<_>>();
        for (group, children) in [
            (ObjectGroup::Tables, objects(&["Customers", "OrderItems", "Orders"], KindOfObject::Table)),
            (ObjectGroup::Views, objects(&["OpenOrders"], KindOfObject::View)),
        ] {
            load(&mut this.navigator, &object_group_id(&connection, database, "", group), children);
        }
        let orders = NavigatorNodeId::Object { connection: connection.clone(), database: database.into(), schema: String::new(), object: "Orders".into() };
        this.navigator.toggle_expansion(&orders);
        this.navigator.select_visible(&orders, false, false);
        this.navigator_ui.generation = this.navigator.generation();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// A Spanner table's page: exact numbers, a commit timestamp, bytes, an array, JSON, and NULL beside the text "NULL".
fn sweep_spanner_grid(c: &mut SweepCapture) -> Result<(), String> {
    use arrow_array::{ArrayRef, BooleanArray, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    c.settle();
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Spanner;
        saved.name = "Spanner shop".into();
        saved.uri = "spanner://shop-example/main-instance/orders-db".into();
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
        let names = ["OrderId", "Customer", "Total", "Paid", "Receipt", "Tags", "Details", "UpdatedAt"];
        let types = ["INT64", "STRING(100)", "NUMERIC", "BOOL", "BYTES(64)", "ARRAY<STRING(MAX)>", "JSON", "TIMESTAMP"];
        let schema = Schema::new(
            names.iter().map(|name| Field::new(*name, if *name == "Paid" { DataType::Boolean } else { DataType::Utf8 }, true)).collect::<Vec<_>>(),
        );
        let text = |values: [Option<&str>; 3]| Arc::new(StringArray::from(values.to_vec())) as ArrayRef;
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![
                text([Some("9223372036854775807"), Some("1002"), Some("1001")]),
                text([Some("Ann O'Brien"), Some("NULL"), None]),
                text([Some("123456789012345678901234567.123456789"), Some("99.99"), None]),
                Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)])),
                text([Some("0x89504e470d0a"), Some("0x"), None]),
                text([Some("[\"gift\",null,\"new\"]"), Some("[]"), None]),
                text([Some("{\"city\":\"Da Nang\"}"), None, Some("[1,2,3]")]),
                text([Some("2026-12-25T03:34:42.282938672Z"), Some("2026-12-24T23:59:59Z"), None]),
            ],
        )
        .expect("a valid batch");
        let columns = names
            .into_iter()
            .zip(types)
            .enumerate()
            .map(|(at, (name, data_type))| engine_driver_api::sql::TableColumn { name: name.into(), data_type: data_type.into(), nullable: at > 0, primary_key: at == 0, ..Default::default() })
            .collect();
        let tab = this.active_id();
        if let Some(target) = this.workspace.tab_mut(tab) {
            target.database = "orders-db".into();
            target.schema = None;
            target.collection = "Orders".into();
            target.title = "Orders".into();
            target.query_mode = Some(crate::query_mode::QueryMode::SqlTable);
            target.sql = "SELECT * FROM `Orders`".into();
        }
        if let Some(runtime) = this.workspace.runtime_mut(tab) {
            runtime.structure_columns = columns;
        }
        let source = ArrowGridSource::new(vec![Arc::new(batch)]).with_driver_types(types.map(str::to_owned));
        this.set_active_grid(GridState::new(GridContentSource::Arrow(source)));
        this.reset_active_view();
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot(&name, c.handle)
}

/// The Properties of an interleaved table, on its constraints: the primary key that starts with the parent's, the
/// `INTERLEAVE` constraint, a check.
fn sweep_spanner_structure(c: &mut SweepCapture) -> Result<(), String> {
    use engine_driver_api::sql::{ConstraintKind, TableColumn, TableConstraint, TableProperties};
    let name = c.name.clone();
    sweep_open_orders(c);
    c.with_app(|this, _, cx| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).expect("the fixture connection");
        saved.kind = crate::connections::ConnectionKind::Spanner;
        saved.name = "Spanner shop".into();
        saved.uri = "spanner://shop-example/main-instance/orders-db".into();
        cx.notify();
    });
    c.with_app(|this, _, cx| {
        let tab_id = this.active_id();
        let column = |name: &str, data_type: &str, primary_key: bool| TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..Default::default() };
        let constraint = |name: &str, kind, columns: &[&str], definition: &str| TableConstraint { name: name.into(), kind, columns: columns.iter().map(|column| (*column).to_owned()).collect(), definition: Some(definition.into()) };
        let properties = TableProperties {
            columns: vec![column("CustomerId", "INT64", true), column("OrderId", "INT64", true), column("Total", "NUMERIC", false)],
            keys: Some(vec![
                constraint("PRIMARY_KEY", ConstraintKind::PrimaryKey, &["CustomerId", "OrderId"], "PRIMARY KEY (CustomerId, OrderId)"),
                constraint("INTERLEAVE", ConstraintKind::Other, &[], "INTERLEAVE IN PARENT Customers ON DELETE CASCADE"),
                constraint("CK_Total", ConstraintKind::Check, &["Total"], "CHECK (Total >= 0)"),
            ]),
            ..TableProperties::default()
        };
        let runtime = this.workspace.runtime_mut(tab_id).unwrap();
        runtime.columns_panel.presentation = crate::columns_panel::Presentation::Columns;
        let key = runtime.columns_panel.props.key.clone().expect("the properties were asked for");
        runtime.columns_panel.props.finish(&key, Ok(properties));
        this.notify_tab(tab_id, cx);
    });
    c.settle();
    c.with_app(|this, window, cx| {
        let tab_id = this.active_id();
        this.select_properties_tab(tab_id, crate::columns_panel::PropertiesTab::Keys, window, cx);
    });
    for _ in 0..4 {
        c.settle();
    }
    c.shot(&name, c.handle)
}

/// The Plan view of a `PROFILE` answer. SYNTHETIC: the document is written here from the REST reference's `QueryPlan`; no
/// Spanner answered it (the emulator returns no plan).
fn sweep_spanner_plan(c: &mut SweepCapture) -> Result<(), String> {
    use engine_plan::{ExplainDialect, ExplainMode, Plan, PlanRows};
    let document = serde_json::json!({
        "queryPlan": { "planNodes": [
            { "displayName": "Distributed Union", "childLinks": [{ "childIndex": 1 }], "executionStats": { "rows": { "total": "6", "unit": "rows" }, "latency": { "total": "1.2", "unit": "msecs" }, "execution_summary": { "num_executions": "1" } } },
            { "index": 1, "displayName": "Cross Apply", "childLinks": [{ "childIndex": 2, "type": "Input" }, { "childIndex": 3, "type": "Map" }], "executionStats": { "rows": { "total": "6", "unit": "rows" }, "latency": { "total": "1.1", "unit": "msecs" }, "execution_summary": { "num_executions": "1" } } },
            { "index": 2, "displayName": "Scan", "metadata": { "scan_type": "IndexScan", "scan_target": "CustomersByName" }, "childLinks": [{ "childIndex": 4, "type": "Seek Condition" }], "executionStats": { "rows": { "total": "2", "unit": "rows" }, "latency": { "total": "300", "unit": "usecs" }, "execution_summary": { "num_executions": "1" } } },
            { "index": 3, "displayName": "Scan", "metadata": { "scan_type": "TableScan", "scan_target": "Orders" }, "executionStats": { "rows": { "total": "6", "unit": "rows" }, "latency": { "total": "700", "unit": "usecs" }, "execution_summary": { "num_executions": "2" } } },
            { "index": 4, "kind": "SCALAR", "displayName": "Function", "shortRepresentation": { "description": "STARTS_WITH($Name, 'Ann')" } }
        ] },
        "queryStats": { "elapsed_time": "1.3 msecs" }
    });
    let rows = PlanRows { columns: vec!["QUERY PLAN".into()], rows: vec![vec![Some(document.to_string())]] };
    let plan = Plan::parse(ExplainDialect::Spanner, ExplainMode::Analyze, &rows).map_err(|error| error.to_string())?;
    sweep_show_plan(c, crate::connections::ConnectionKind::Spanner, ExplainDialect::Spanner, ExplainMode::Analyze, plan, 2)
}
