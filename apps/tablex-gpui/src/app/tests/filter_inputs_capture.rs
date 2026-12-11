// Offscreen captures of the filter inputs (dark and light, headless renderer, real text system; Metal on macOS, wgpu on Linux): the WHERE box marked for a text
// that cannot be right and for what the server refused, the SQL builder's column picker with a name typed, and the MongoDB
// builder's field picker with a nested path typed. Dev-only:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_filter_input_screens -- --ignored --nocapture --test-threads=1

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_filter_input_screens() {
    use crate::app::results::sql_table::SqlField;
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();

    for (theme_name, mode) in [("dark", gpui_component::ThemeMode::Dark), ("light", gpui_component::ThemeMode::Light)] {
        for (scenario_kind, fixture) in [("connection-tree", "sample"), ("mongo-grid", "populated")] {
            let mut scenario = UiScenario::from_args(["tablex-gpui", "--ui-scenario", scenario_kind, "--ui-fixture", fixture]).unwrap().unwrap();
            // The fixture answers at once, so the tree opens as fast as the capture clicks it.
            scenario.delay = Duration::ZERO;
            scenario.timeout_delay = Duration::ZERO;
            let mut cx = gpui::HeadlessAppContext::with_platform(
                // macOS builds it before `main` (see `MAIN_THREAD_TEXT_SYSTEM`); Linux has no such constraint.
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
                .open_window(gpui::size(gpui::px(1280.0), gpui::px(760.0)), |window, cx| {
                    let view = cx.new(|cx| AppRoot::new_for_scenario(scenario, cx));
                    cx.new(|cx| gpui_component::Root::new(view, window, cx))
                })
                .expect("the capture window opens");
            let handle: gpui::AnyWindowHandle = window.into();
            let root = window.entity(&cx).expect("root");
            let app = cx.update(|app| root.read(app).view().clone().downcast::<AppRoot>().expect("AppRoot"));
            let settle = |cx: &mut gpui::HeadlessAppContext| {
                for _ in 0..40 {
                    cx.run_until_parked();
                    cx.update_window(handle, |_, window, _| window.refresh()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            };
            let shoot = |cx: &mut gpui::HeadlessAppContext, name: &str| {
                let image = cx.capture_screenshot(handle).expect("the headless renderer draws the window");
                let path = dir.join(format!("{name}-{theme_name}.png"));
                image.save(&path).expect("write the PNG");
                eprintln!("wrote {}", path.display());
            };
            let click = |cx: &mut gpui::HeadlessAppContext, x: f32, y: f32| {
                cx.update_window(handle, |_, window, app| {
                    let position = gpui::point(gpui::px(x), gpui::px(y));
                    window.dispatch_event(
                        gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { position, modifiers: Default::default(), button: gpui::MouseButton::Left, click_count: 1, first_mouse: false }),
                        app,
                    );
                    window.dispatch_event(gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { position, modifiers: Default::default(), button: gpui::MouseButton::Left, click_count: 1 }), app);
                })
                .unwrap();
                settle(cx);
            };
            settle(&mut cx);
            if scenario_kind == "connection-tree" {
                for label in ["Postgres fixture", "warehouse", "public", "Tables", "orders"] {
                    let row = cx.update(|app_cx| {
                        app.read(app_cx).navigator.visible_rows().into_iter().find(|row| row.label == label).expect("fixture navigator row")
                    });
                    cx.update_window(handle, |_, _, app_cx| {
                        app.update(app_cx, |this, cx| {
                            if label == "orders" {
                                this.handle_navigator_open(&row, cx)
                            } else {
                                this.handle_navigator_disclosure(&row, cx)
                            }
                        })
                    })
                    .unwrap();
                    settle(&mut cx);
                }
                let tab_id = cx.update(|app_cx| app.read(app_cx).workspace.active_tab().expect("the table tab").id);
                // A text that cannot be right: the box is marked, with no run.
                cx.update_window(handle, |_, window, app_cx| {
                    app.update(app_cx, |this, cx| {
                        this.write_sql_table_field(tab_id, SqlField::Where, "id > 1; DROP TABLE orders", window, cx);
                        this.notify_tab(tab_id, cx);
                    })
                })
                .unwrap();
                settle(&mut cx);
                shoot(&mut cx, "sql-where-text-error");
                // What the server refused: the same mark, on the text that ran.
                cx.update_window(handle, |_, window, app_cx| {
                    app.update(app_cx, |this, cx| {
                        this.write_sql_table_field(tab_id, SqlField::Where, "nope = 1", window, cx);
                        this.submit_sql_table_query(tab_id, cx);
                    })
                })
                .unwrap();
                settle(&mut cx);
                shoot(&mut cx, "sql-where-server-error");
                cx.update_window(handle, |_, window, app_cx| {
                    app.update(app_cx, |this, cx| this.clear_sql_table_field(tab_id, SqlField::Where, window, cx))
                })
                .unwrap();
                settle(&mut cx);
                // The builder's column picker: opened, a name typed that no column has.
                cx.update_window(handle, |_, _, app_cx| app.update(app_cx, |this, cx| this.set_sql_filter_open(tab_id, true, cx))).unwrap();
                settle(&mut cx);
                shoot(&mut cx, "sql-filter-builder");
                click(&mut cx, 358.0, 213.0);
                shoot(&mut cx, "sql-filter-picker-open");
                let picker = cx.update(|app_cx| {
                    let this = app.read(app_cx);
                    this.sql_table_ui.filter.editors_for_test(tab_id, 1).expect("the rule's editors").0
                });
                cx.update_window(handle, |_, window, app_cx| picker.update(app_cx, |state, cx| state.set_query("orders.total", window, cx))).unwrap();
                settle(&mut cx);
                shoot(&mut cx, "sql-filter-picker-typed");
            } else {
                // MongoDB: the builder's field picker with a nested path typed.
                click(&mut cx, 382.0, 127.0);
                shoot(&mut cx, "mongo-filter-builder");
                click(&mut cx, 449.0, 277.0);
                let picks = cx.update(|app_cx| {
                    app.read(app_cx).mongo_ui.filter_field_picks.values().map(|entry| entry.pick.clone()).collect::<Vec<_>>()
                });
                let picker = picks.first().expect("the rule's field picker").clone();
                cx.update_window(handle, |_, window, app_cx| picker.update(app_cx, |state, cx| state.set_query("address.city", window, cx))).unwrap();
                settle(&mut cx);
                shoot(&mut cx, "mongo-filter-picker-typed");
            }
        }
    }
}
