use super::*;
use engine_storage::connection::SavedConnectionRecord;
use std::io::{Read, Write};

impl AppRoot {
    pub(super) fn copy_selected_sidebar_configs_with(
        &mut self,
        snapshot: &[String],
        mut fetch: impl FnMut(&str) -> Result<SavedConnectionRecord, String>,
        cx: &mut Context<Self>,
    ) -> Result<usize, String> {
        let current = self.selected_sidebar_connection_ids()?;
        if current != snapshot {
            return Err(t!("app_text.selection_changed_retry_copying").into());
        }
        let records = snapshot
            .iter()
            .map(|id| fetch(id))
            .collect::<Result<Vec<_>, _>>()?;
        let data = crate::connections::export_connection_configs(&records)?;
        let json =
            String::from_utf8(data).map_err(|_| t!("app_text.could_not_encode_connection"))?;
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(json));
        self.sidebar.notice = Some(t!("app_text.copied_redacted_connection_2", p1 = snapshot.len()).into_owned());
        cx.notify();
        Ok(snapshot.len())
    }

    pub(super) fn copy_selected_sidebar_configs(
        &mut self,
        snapshot: &[String],
        cx: &mut Context<Self>,
    ) -> Result<usize, String> {
        if self.scenario_ui.service.is_some() {
            return Err(t!("app_text.config_export_unavailable_in_a_ui").into());
        }
        let result = self.copy_selected_sidebar_configs_with(
            snapshot,
            |id| {
                engine_storage::connection::get_connection(
                    &crate::connections::storage_connection_id(id),
                )
                .map_err(|error| t!("app_text.could_not_read_saved_connection", error = error).into_owned())?
                .ok_or_else(|| t!("app_text.saved_connection_not_found").into())
            },
            cx,
        );
        if let Err(error) = &result {
            self.report_error(Area::Export, None, error);
            self.sidebar.notice = Some(error.clone());
            cx.notify();
        }
        result
    }

    pub(super) fn sidebar_single_config_copy_target(&self) -> Option<String> {
        if self.navigator.selected_ids().len() != 1 {
            return None;
        }
        let NavigatorNodeId::Connection { connection } = self.navigator.selected()? else {
            return None;
        };
        self.navigator
            .action_target(self.navigator.selected()?)
            .map(|_| connection.clone())
    }

    pub(super) fn copy_sidebar_connection_config(
        &mut self,
        connection: &str,
        cx: &mut Context<Self>,
    ) {
        let result = (|| -> Result<String, String> {
            if self.scenario_ui.service.is_some() {
                return Err(t!("app_text.config_export_unavailable_in_a_ui").into());
            }
            if !self
                .saved_connections
                .iter()
                .any(|saved| saved.matches_id(connection))
            {
                return Err(t!("app_text.saved_connection_not_found").into());
            }
            let record = engine_storage::connection::get_connection(
                &crate::connections::storage_connection_id(connection),
            )
            .map_err(|error| t!("app_text.could_not_read_saved_connection", error = error).into_owned())?
            .ok_or(t!("app_text.saved_connection_not_found"))?;
            let bytes = crate::connections::export_connection_configs(&[record])?;
            String::from_utf8(bytes).map_err(|_| t!("app_text.could_not_encode_connection").into())
        })();
        match result {
            Ok(json) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(json));
                self.sidebar.notice = Some(
                    t!("app_text.copied_redacted_connection").into(),
                );
            }
            Err(error) => {
                self.report_error(Area::Export, None, &error);
                self.sidebar.notice = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn paste_sidebar_connection_config(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let data = cx.read_from_clipboard().and_then(|item| item.text());
        let Some(data) = data else {
            self.sidebar.notice = Some(t!("app_text.clipboard_has_no_connection").into());
            cx.notify();
            return;
        };
        self.preview_sidebar_config_import(data.as_bytes(), window, cx);
    }

    fn preview_sidebar_config_import(
        &mut self,
        bytes: &[u8],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        let records = match crate::connections::stage_connection_configs(bytes, current_time()) {
            Ok(records) => records,
            Err(error) => {
                self.report_error(Area::Connect, None, &error);
                self.sidebar.notice = Some(error);
                cx.notify();
                return;
            }
        };
        let mut summary = records
            .iter()
            .take(5)
            .map(|record| format!("{} ({})", record.name, record.db_type))
            .collect::<Vec<_>>()
            .join(", ");
        if records.len() > 5 {
            summary.push_str(&t!("app_text.and_more", p1 = records.len() - 5).into_owned());
        }
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let records = records.clone();
            let summary = summary.clone();
            dialog.title(t!("app_text.import_connection_configurations_2"))
                .child(t!("app_text.import_saved_connections_credentials", p1 = records.len(), summary = summary).into_owned())
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("app_text.import_2")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    let _ = root.update(cx, |this, cx| this.commit_sidebar_config_import(records.clone(), cx));
                    true
                })
        });
        cx.notify();
    }

    fn commit_sidebar_config_import(
        &mut self,
        records: Vec<SavedConnectionRecord>,
        cx: &mut Context<Self>,
    ) {
        let count = records.len();
        let background = cx.background_executor().spawn(async move {
            smol::unblock(move || engine_storage::connection::upsert_connections_batch(&records))
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = background.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.sidebar.notice = None;
                        this.refresh_saved_connections(cx);
                        if this.sidebar.notice.is_none() {
                            this.sidebar.notice = Some(t!("app_text.imported_connections_re_enter", count = count).into_owned());
                        }
                    }
                    Err(error) => {
                        this.report_error(Area::Connect, None, format!("Connection import failed; no connections were changed: {error}"));
                        this.sidebar.notice = Some(t!("app_text.connection_import_failed_no", error = error).into_owned());
                    }
                }
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn import_sidebar_config_file(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        let prompt = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t!("app_text.import_connection_configurations").into()),
        });
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let selection = prompt.await;
            let path = match selection {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) => return,
                _ => {
                    let _ = this.update(cx, |this, cx| {
                        this.sidebar.notice =
                            Some(t!("app_text.could_not_open_connection").into());
                        cx.notify();
                    });
                    return;
                }
            };
            let Some(path) = path else {
                return;
            };
            let data = cx
                .background_executor()
                .spawn(async move {
                    smol::unblock(move || -> Result<Vec<u8>, String> {
                        let mut file = std::fs::File::open(path)
                            .map_err(|error| t!("app_text.could_not_read_configuration", error = error).into_owned())?;
                        let mut data = Vec::new();
                        Read::by_ref(&mut file)
                            .take(1_048_577)
                            .read_to_end(&mut data)
                            .map_err(|error| t!("app_text.could_not_read_configuration", error = error).into_owned())?;
                        Ok(data)
                    })
                    .await
                })
                .await;
            match data {
                Ok(data) => {
                    let _ = handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.preview_sidebar_config_import(&data, window, cx)
                        });
                    });
                }
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.report_error(Area::Connect, None, &error);
                        this.sidebar.notice = Some(error);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub(super) fn export_sidebar_config_file(
        &mut self,
        ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        let live = if ids.len() > 1 {
            self.selected_sidebar_connection_ids().ok() == Some(ids.to_vec())
        } else {
            ids.first().is_some_and(|id| {
                self.navigator
                    .action_target(&NavigatorNodeId::Connection {
                        connection: id.clone(),
                    })
                    .is_some()
            })
        };
        if !live {
            self.sidebar.notice =
                Some(t!("app_text.selection_changed_retry_exporting").into());
            cx.notify();
            return;
        }
        let result = (|| -> Result<Vec<SavedConnectionRecord>, String> {
            if ids.is_empty() {
                return Err(t!("app_text.select_connections_before_exporting").into());
            }
            ids.iter()
                .map(|id| {
                    if !self
                        .saved_connections
                        .iter()
                        .any(|saved| saved.matches_id(id))
                    {
                        return Err(t!("app_text.saved_connection_not_found").into());
                    }
                    engine_storage::connection::get_connection(
                        &crate::connections::storage_connection_id(id),
                    )
                    .map_err(|error| t!("app_text.could_not_read_saved_connection", error = error).into_owned())?
                    .ok_or_else(|| t!("app_text.saved_connection_not_found").into())
                })
                .collect()
        })();
        let records = match result {
            Ok(records) => records,
            Err(error) => {
                self.report_error(Area::Export, None, &error);
                self.sidebar.notice = Some(error);
                cx.notify();
                return;
            }
        };
        let json = match crate::connections::export_connection_configs(&records) {
            Ok(json) => json,
            Err(error) => {
                self.report_error(Area::Export, None, &error);
                self.sidebar.notice = Some(error);
                cx.notify();
                return;
            }
        };
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let json = json.clone();
            let count = records.len();
            dialog.title(t!("app_text.export_connection_configurations"))
                .child(t!("app_text.export_connections_without", count = count).into_owned())
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("app_text.choose_file")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    let _ = root.update(cx, |this, cx| this.choose_sidebar_config_export(json.clone(), cx));
                    true
                })
        });
    }

    fn choose_sidebar_config_export(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        let directory = crate::platform::save_dialog_dir();
        let prompt = crate::platform::prompt_for_new_path(cx, &directory, "tablex-connections.json");
        cx.spawn(async move |this, cx| {
            let selection = prompt.await;
            let path = match selection {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                _ => {
                    let _ = this.update(cx, |this, cx| {
                        this.sidebar.notice =
                            Some(t!("app_text.could_not_open_connection_export").into());
                        cx.notify();
                    });
                    return;
                }
            };
            let result = cx
                .background_executor()
                .spawn(async move {
                    smol::unblock(move || -> std::io::Result<()> {
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&path)?;
                        let result = file.write_all(&bytes).and_then(|_| file.sync_all());
                        if let Err(error) = result {
                            return match std::fs::remove_file(&path) {
                                Ok(()) => Err(error),
                                Err(cleanup) => Err(std::io::Error::new(
                                    error.kind(),
                                    format!(
                                        "{error}; could not remove incomplete export: {cleanup}"
                                    ),
                                )),
                            };
                        }
                        Ok(())
                    })
                    .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = &result {
                    this.report_error(Area::Export, None, format!("Could not export connection configuration: {error}"));
                }
                this.sidebar.notice = Some(match result {
                    Ok(()) => t!("app_text.exported_redacted_connection").into(),
                    Err(error) => t!("app_text.could_not_export_connection", error = error).into_owned(),
                });
                cx.notify();
            });
        })
        .detach();
    }
}
