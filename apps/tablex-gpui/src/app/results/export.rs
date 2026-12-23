use super::super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ContextExportFormat {
    Csv,
    CsvWithHeaders,
    Json,
    Markdown,
    Html,
    Sql,
    Text,
    Xlsx,
    Xml,
    Parquet,
}

impl ContextExportFormat {
    pub(in crate::app) const ALL: &'static [(Self, &'static str)] = &[
        (Self::Csv, "CSV"),
        (Self::CsvWithHeaders, "CSV with Headers"),
        (Self::Xlsx, "XLSX"),
        (Self::Parquet, "Parquet"),
        (Self::Json, "JSON"),
        (Self::Xml, "XML"),
        (Self::Markdown, "Markdown"),
        (Self::Html, "HTML"),
        (Self::Sql, "SQL INSERT"),
        (Self::Text, "Text with Headers"),
    ];

    /// The icon of a format in a menu: the kind of file it makes.
    pub(in crate::app) fn icon(self) -> Icon {
        menu_icon(match self {
            Self::Csv | Self::CsvWithHeaders | Self::Xlsx | Self::Parquet => Lucide::FileSpreadsheet,
            Self::Json => Lucide::FileBraces,
            Self::Xml | Self::Html | Self::Sql => Lucide::FileCode,
            Self::Markdown | Self::Text => Lucide::FileText,
        })
    }

    /// The name of a format in a menu: the formats' own names stay, the "with Headers" ones are text.
    pub(in crate::app) fn menu_name(self, name: &'static str) -> std::borrow::Cow<'static, str> {
        match self {
            Self::CsvWithHeaders => t!("grid.export_csv_headers"),
            Self::Text => t!("grid.export_text_headers"),
            _ => name.into(),
        }
    }
}

/// What an export adds to the data (the XLSX options of Settings -> Copy and export, and the HTML title).
#[derive(Clone, Debug, Default)]
pub(in crate::app) struct ExportExtras {
    /// The statement that made the result: an XLSX workbook gets a sheet with it.
    pub sql: Option<String>,
    /// The XLSX column headers when they are not the column names (the columns' comments).
    pub headers: Option<Vec<String>>,
}

/// A standalone HTML page with the data as a table: the cells are text, a NULL is marked and the markup escaped.
fn write_html(path: &std::path::Path, data: &super::copy::CopyData, title: &str) -> Result<(), String> {
    use super::copy::xml_escape;
    use std::io::Write as _;
    let file = std::fs::File::create(path).map_err(|error| error.to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    let written = (|| -> std::io::Result<()> {
        write!(
            writer,
            "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n<style>\n\
             body{{font:13px/1.4 system-ui,sans-serif;margin:24px;color:#17202a;background:#fff}}\n\
             table{{border-collapse:collapse}}\n\
             th,td{{border:1px solid #cbd2dc;padding:4px 10px;text-align:left;vertical-align:top;white-space:pre-wrap}}\n\
             th{{background:#e8ebef;position:sticky;top:0}}\n\
             tr:nth-child(even) td{{background:#f7f8fa}}\n\
             td.null{{color:#8a94a3;font-style:italic}}\n\
             @media (prefers-color-scheme:dark){{body{{color:#e6e9ee;background:#14171c}}th,td{{border-color:#2f3640}}th{{background:#222831}}tr:nth-child(even) td{{background:#191d23}}td.null{{color:#7d8794}}}}\n\
             </style>\n</head>\n<body>\n<table>\n<thead><tr>",
            xml_escape(title)
        )?;
        for name in &data.columns {
            write!(writer, "<th>{}</th>", xml_escape(name))?;
        }
        writer.write_all(b"</tr></thead>\n<tbody>\n")?;
        for row in &data.rows {
            writer.write_all(b"<tr>")?;
            for cell in row {
                if cell.is_null() {
                    writer.write_all(b"<td class=\"null\">NULL</td>")?;
                } else {
                    write!(writer, "<td>{}</td>", xml_escape(cell.plain_text()))?;
                }
            }
            writer.write_all(b"</tr>\n")?;
        }
        writer.write_all(b"</tbody>\n</table>\n</body>\n</html>\n")?;
        writer.flush()
    })();
    if let Err(error) = written {
        drop(writer);
        let _ = std::fs::remove_file(path);
        return Err(error.to_string());
    }
    Ok(())
}

/// Writes `data` to `path`; the rows written and, for JSON, a note when
/// repeated column names had to be made unique. `defaults` are the "export
/// defaults" settings: CSV uses their delimiter, header choice and NULL text.
/// `data_types` are the SQL types of the columns, for the typed columns of a Parquet
/// file (empty: every column is text).
pub(in crate::app) fn export_context_data(
    path: &std::path::Path,
    data: &super::copy::CopyData,
    format: ContextExportFormat,
    defaults: &crate::settings::ExportDefaults,
    data_types: &[String],
    extras: &ExportExtras,
) -> Result<(usize, Option<String>), String> {
    if format == ContextExportFormat::Html {
        write_html(path, data, if data.table.is_empty() { "Result" } else { &data.table })?;
        return Ok((data.rows.len(), None));
    }
    // The delimited formats are written row by row to the file.
    let dsv = match format {
        ContextExportFormat::Csv | ContextExportFormat::CsvWithHeaders => {
            Some(super::copy::DsvOptions {
                column_separator: defaults.delimiter.clone(),
                null_text: defaults.null_text.clone(),
                include_headers: format == ContextExportFormat::CsvWithHeaders || defaults.header,
                ..Default::default()
            })
        }
        ContextExportFormat::Text => Some(super::copy::DsvOptions::single('\t', true)),
        _ => None,
    };
    if let Some(options) = dsv {
        let file = std::fs::File::create(path).map_err(|error| error.to_string())?;
        let mut writer = std::io::BufWriter::new(file);
        let written = data
            .write_dsv(&mut writer, &options)
            .and_then(|()| std::io::Write::flush(&mut writer).map_err(|error| error.to_string()));
        if let Err(error) = written {
            drop(writer);
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        return Ok((data.rows.len(), None));
    }
    if format == ContextExportFormat::Xlsx {
        let columns = extras.headers.clone().filter(|headers| headers.len() == data.columns.len()).unwrap_or_else(|| data.columns.clone());
        // With the sheet of the SQL the workbook has two sheets: the one writer that makes those.
        if let Some(sql) = &extras.sql {
            let sheet = super::xlsx_book::Sheet {
                name: if data.table.is_empty() { "Result".into() } else { data.table.clone() },
                columns,
                rows: data.rows.iter().map(|row| row.iter().map(|cell| (!cell.is_null()).then(|| std::borrow::Cow::Borrowed(cell.plain_text()))).collect()).collect(),
            };
            let statements = [(sheet.name.clone(), sql.clone())];
            return super::xlsx_book::write_workbook(path, &[sheet], &statements).map(|rows| (rows, None)).inspect_err(|_| {
                let _ = std::fs::remove_file(path);
            });
        }
        let mut writer = TableExporter::create(
            path,
            ExportFormat::Xlsx,
            ExportDialect::Postgres,
            data.table.clone(),
            columns,
        )?;
        for row in &data.rows {
            let values = row
                .iter()
                .map(|cell| cell.plain_text().to_string())
                .collect::<Vec<_>>();
            writer.write_rows(&[values])?;
        }
        return Ok((writer.finish()?, None));
    }
    if matches!(format, ContextExportFormat::Xml | ContextExportFormat::Parquet) {
        // Typed cells go to the writer one row at a time; a file that failed half way is not left behind.
        let written = (|| {
            let mut writer = if format == ContextExportFormat::Parquet {
                let (names, _) = super::copy::unique_column_names(data.columns.iter().map(String::as_str));
                let columns = names
                    .into_iter()
                    .enumerate()
                    .map(|(index, name)| (name, data_types.get(index).map_or(engine_export::ParquetType::Text, |data_type| super::column_type::parquet_type(data_type))))
                    .collect();
                TableExporter::create_parquet(path, columns, engine_export::ParquetCompression::default())?
            } else {
                TableExporter::create(path, ExportFormat::Xml, ExportDialect::Postgres, data.table.clone(), data.columns.clone())?
            };
            for row in &data.rows {
                let cells: Vec<engine_export::ExportCell<'_>> = row
                    .iter()
                    .map(|cell| if cell.is_null() { engine_export::ExportCell::Null } else { engine_export::ExportCell::Text(cell.plain_text()) })
                    .collect();
                writer.write_cells(&cells)?;
            }
            writer.finish()
        })();
        return match written {
            Ok(rows) => Ok((rows, None)),
            Err(error) => {
                let _ = std::fs::remove_file(path);
                Err(error)
            }
        };
    }
    let copy_format = match format {
        ContextExportFormat::Json => super::copy::CopyFormat::Json,
        ContextExportFormat::Markdown => super::copy::CopyFormat::Markdown,
        ContextExportFormat::Sql => super::copy::CopyFormat::SqlInsert,
        ContextExportFormat::Html
        | ContextExportFormat::Csv
        | ContextExportFormat::CsvWithHeaders
        | ContextExportFormat::Text
        | ContextExportFormat::Xlsx
        | ContextExportFormat::Xml
        | ContextExportFormat::Parquet => unreachable!(),
    };
    // A file is not the clipboard: no copy limit.
    std::fs::write(path, data.format_up_to(copy_format, usize::MAX)?).map_err(|error| error.to_string())?;
    let notice = (format == ContextExportFormat::Json)
        .then(|| super::copy::renamed_columns_notice(&data.json_columns().1))
        .flatten();
    Ok((data.rows.len(), notice))
}

/// What the background job needs: everything is owned, nothing reaches back into the app.
struct ExportJob {
    path: std::path::PathBuf,
    data: super::copy::CopyData,
    format: ContextExportFormat,
    defaults: crate::settings::ExportDefaults,
    data_types: Vec<String>,
    extras: ExportExtras,
}

impl AppRoot {
    /// Collects the cells on the UI thread (one pass over what is on the page, no formatting) and
    /// hands them to the background executor, which creates the folder, formats and writes the file
    /// (`export_context_data`): a large page never blocks the window. A notification says the export
    /// started, the dialog says how it ended.
    pub(in crate::app) fn export_context_selection(
        &mut self,
        tab_id: u64,
        format: ContextExportFormat,
        entire_page: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let job = (|| {
            let tab = self.workspace.tab(tab_id).ok_or("No active result tab")?;
            if format == ContextExportFormat::Sql && tab.query_mode.is_mongo_find()
            {
                return Err("SQL export is unavailable for MongoDB".into());
            }
            let row_end = self
                .grid(tab_id)
                .row_count()
                .checked_sub(1)
                .ok_or("No rows to export")?;
            let col_end = self
                .display_column_count(tab_id)
                .checked_sub(1)
                .ok_or("No columns to export")?;
            // The page, or the selected cells: one rectangle, or a rectangle per span of picked columns.
            let blocks = if entire_page {
                vec![crate::grid::CellRange {
                    start: CellPosition { row: 0, column: 0 },
                    end: CellPosition {
                        row: row_end,
                        column: col_end,
                    },
                }]
            } else {
                self.selection_blocks(tab_id)
            };
            if blocks.is_empty() {
                return Err("Select cells to export".into());
            }
            // What is stored: a row staged for insert is not saved data yet.
            let data = self.collect_copy_context_blocks(tab_id, &blocks, usize::MAX, true)?;
            if format == ContextExportFormat::Sql {
                self.validate_sql_copy_context(
                    tab_id,
                    data.columns.first().ok_or("No SQL column selected")?,
                )?;
            }
            let ext = match format {
                ContextExportFormat::Csv | ContextExportFormat::CsvWithHeaders => "csv",
                ContextExportFormat::Json => "json",
                ContextExportFormat::Markdown => "md",
                ContextExportFormat::Html => "html",
                ContextExportFormat::Sql => "sql",
                ContextExportFormat::Text => "txt",
                ContextExportFormat::Xlsx => "xlsx",
                ContextExportFormat::Xml => "xml",
                ContextExportFormat::Parquet => "parquet",
            };
            // Typed Parquet columns: a MongoDB result has no column types (its documents differ), so it is all text.
            let data_types = if format == ContextExportFormat::Parquet && !tab.query_mode.is_mongo_find() {
                blocks
                    .iter()
                    .flat_map(|block| block.normalized().start.column..=block.normalized().end.column)
                    .map(|column| {
                        self.source_column_for_display(tab_id, column)
                            .and_then(|source| self.resolved_column_type(tab_id, source))
                            .map(|data_type| super::column_type::parquet_source_type(self.tab_connection_kind(tab_id), &data_type))
                            .unwrap_or_default()
                    })
                    .collect()
            } else {
                Vec::new()
            };
            // The XLSX options: a sheet with the statement, the columns' comments as the header row.
            let mut extras = ExportExtras::default();
            if format == ContextExportFormat::Xlsx {
                if self.settings.results.export.xlsx_sql_sheet {
                    extras.sql = self
                        .workspace
                        .runtime(tab_id)
                        .and_then(|runtime| runtime.last_executed_query.clone())
                        .or_else(|| Some(tab.sql.clone()))
                        .filter(|sql| !sql.trim().is_empty());
                }
                if self.settings.results.export.xlsx_comment_headers {
                    let comments = self.column_comments(tab_id);
                    extras.headers = Some(data.columns.iter().map(|name| comments.get(name.as_str()).map_or_else(|| name.clone(), |comment| (*comment).to_owned())).collect());
                }
            }
            let safe_table = tab
                .collection
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>();
            let folder = Some(self.settings.results.export.folder.trim())
                .filter(|folder| !folder.is_empty())
                .map(std::path::PathBuf::from)
                .or_else(crate::platform::exports_dir);
            let path = folder
                .ok_or("Downloads directory unavailable")?
                .join(format!(
                    "{}-{}.{}",
                    if safe_table.is_empty() {
                        "query"
                    } else {
                        safe_table.as_str()
                    },
                    uuid::Uuid::new_v4(),
                    ext
                ));
            Ok::<_, String>(ExportJob { path, data, format, defaults: self.settings.results.export.clone(), data_types, extras })
        })();
        let job = match job {
            Ok(job) => job,
            Err(error) => {
                self.export_finished(tab_id, Err(error), window, cx);
                return;
            }
        };
        window.push_notification(format!("Exporting {} row{}\u{2026}", job.data.rows.len(), if job.data.rows.len() == 1 { "" } else { "s" }), cx);
        let task = cx.background_executor().spawn(async move {
            let ExportJob { path, data, format, defaults, data_types, extras } = job;
            let written = path
                .parent()
                .ok_or_else(|| "Export directory unavailable".to_string())
                .and_then(|folder| std::fs::create_dir_all(folder).map_err(|error| error.to_string()))
                .and_then(|()| export_context_data(&path, &data, format, &defaults, &data_types, &extras));
            written.map(|(rows, notice)| (rows, notice, path))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| this.export_finished(tab_id, result, window, cx));
        })
        .detach();
    }

    /// The result sets of the tab's script run (two or more), as the sheets of one workbook, with the sheet of the
    /// statements that made them when the setting asks for it. The cells are read here, on the UI thread, one pass over
    /// the pages the run kept; the file is written in the background.
    pub(in crate::app) fn export_all_result_sets(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let job = (|| {
            let view = self.workspace.runtime(tab_id).and_then(|runtime| runtime.script.as_ref()).ok_or("This run has no result sets")?;
            let (sheets, statements) = script_workbook(view, self.settings.results.export.xlsx_sql_sheet);
            if sheets.is_empty() {
                return Err("This run has no result sets".to_string());
            }
            let folder = Some(self.settings.results.export.folder.trim())
                .filter(|folder| !folder.is_empty())
                .map(std::path::PathBuf::from)
                .or_else(crate::platform::exports_dir)
                .ok_or("Downloads directory unavailable")?;
            Ok::<_, String>((folder.join(format!("results-{}.xlsx", uuid::Uuid::new_v4())), sheets, statements))
        })();
        let (path, sheets, statements) = match job {
            Ok(job) => job,
            Err(error) => {
                self.export_finished(tab_id, Err(error), window, cx);
                return;
            }
        };
        window.push_notification(format!("Exporting {} result sets\u{2026}", sheets.len()), cx);
        let task = cx.background_executor().spawn(async move {
            std::fs::create_dir_all(path.parent().ok_or_else(|| "Export directory unavailable".to_string())?).map_err(|error| error.to_string())?;
            super::xlsx_book::write_workbook(&path, &sheets, &statements)
                .map(|written| (written, None, path.clone()))
                .inspect_err(|_| {
                    let _ = std::fs::remove_file(&path);
                })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| this.export_finished(tab_id, result, window, cx));
        })
        .detach();
    }

    /// How an export ended: the dialog, and the error log for a failure.
    fn export_finished(
        &mut self,
        tab_id: u64,
        result: Result<(usize, Option<String>, std::path::PathBuf), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok((rows, notice, path)) => window.open_alert_dialog(cx, move |dialog, _, _| {
                dialog.title("Export complete").child(format!(
                    "Exported {rows} row{} to {}{}",
                    if rows == 1 { "" } else { "s" },
                    path.display(),
                    notice
                        .as_ref()
                        .map(|notice| format!("\n{notice}"))
                        .unwrap_or_default()
                ))
            }),
            Err(error) => {
                self.report_error(Area::Export, None, &error);
                window.open_alert_dialog(cx, move |dialog, _, _| {
                    dialog.title("Export failed").child(error.clone())
                })
            }
        };
        self.notify_tab(tab_id, cx);
    }
}

/// The sheets of the run's result sets (named like their tabs, "Result 1"...) and, when `with_sql`, the statements
/// that made each.
fn script_workbook(view: &crate::script_run::ScriptView, with_sql: bool) -> (Vec<super::xlsx_book::Sheet<'static>>, Vec<(String, String)>) {
    use crate::grid::{CellPosition, GridSource as _};
    let mut sheets = Vec::new();
    let mut statements = Vec::new();
    for (index, result) in view.results.iter().enumerate() {
        let source = &result.source;
        let columns: Vec<String> = (0..source.column_count()).map(|column| source.column_name(column).unwrap_or_default().to_owned()).collect();
        let rows = (0..source.row_count())
            .map(|row| {
                (0..columns.len())
                    .map(|column| {
                        let position = CellPosition { row, column };
                        (source.cell_state(position) == crate::grid::CellState::Value).then(|| std::borrow::Cow::Owned(source.full_cell_text(position).or_else(|| source.cell_text(position).map(|text| text.to_string())).unwrap_or_default()))
                    })
                    .collect()
            })
            .collect();
        let name = format!("Result {}", index + 1);
        if with_sql {
            if let Some(report) = view.statement_of(index) {
                statements.push((name.clone(), report.sql.clone()));
            }
        }
        sheets.push(super::xlsx_book::Sheet { name, columns, rows });
    }
    (sheets, statements)
}

#[cfg(test)]
mod export_selection_tests {
    use super::*;

    #[test]
    fn export_formats_write_only_supplied_rows_into_temp_files() {
        let data = super::super::copy::CopyData {
            columns: vec!["id".into()],
            rows: vec![vec![super::super::copy::CopyCell::new("7", "int64", false)]],
            table: "orders".into(),
            schema: Some("sales".into()),
            key_column: Some("id".into()),
            keys: vec![super::super::copy::CopyCell::new("7", "int64", false)],
            target: super::super::copy::SqlTarget::POSTGRES,
        };
        let path = std::env::temp_dir().join(format!("tablex-export-{}.csv", uuid::Uuid::new_v4()));
        assert_eq!(
            export_context_data(
                &path,
                &data,
                ContextExportFormat::CsvWithHeaders,
                &crate::settings::ExportDefaults::default(),
                &[],
                &ExportExtras::default()
            )
            .unwrap()
            .0,
            1
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "id\n7");
        std::fs::remove_file(path).unwrap();
        let path =
            std::env::temp_dir().join(format!("tablex-export-{}.xlsx", uuid::Uuid::new_v4()));
        assert_eq!(
            export_context_data(
                &path,
                &data,
                ContextExportFormat::Xlsx,
                &crate::settings::ExportDefaults::default(),
                &[],
                &ExportExtras::default()
            )
            .unwrap()
            .0,
            1
        );
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        std::fs::remove_file(path).unwrap();
    }

    fn two_column_data() -> super::super::copy::CopyData {
        use super::super::copy::CopyCell;
        super::super::copy::CopyData {
            columns: vec!["id".into(), "note <b>".into()],
            rows: vec![
                vec![CopyCell::new("1", "int64", false), CopyCell::new("a & <i>b</i>", "text", false)],
                vec![CopyCell::new("2", "int64", false), CopyCell::new("", "text", true)],
            ],
            table: "orders".into(),
            schema: None,
            key_column: None,
            keys: vec![],
            target: super::super::copy::SqlTarget::POSTGRES,
        }
    }

    fn sheet_names_and_strings(path: &std::path::Path) -> (Vec<String>, String) {
        use std::io::Read as _;
        let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        // The strings are shared ones, or inline in the sheets (the single-sheet writer is constant-memory).
        let files: Vec<String> = archive.file_names().filter_map(Result::ok).filter(|name| name.starts_with("xl/worksheets/") || name == "xl/sharedStrings.xml").map(|name| name.into_owned()).collect();
        let mut read = |name: &str| {
            let mut text = String::new();
            archive.by_name(name).unwrap().read_to_string(&mut text).unwrap();
            text
        };
        let workbook = read("xl/workbook.xml");
        let names = workbook.split("<sheet name=\"").skip(1).filter_map(|part| part.split('"').next()).map(str::to_owned).collect();
        let strings = files.iter().map(|name| read(name)).collect::<Vec<_>>().join("\n");
        (names, strings)
    }

    #[test]
    fn html_export_is_a_standalone_page_with_the_markup_escaped_and_a_null_marked() {
        let path = std::env::temp_dir().join(format!("tablex-export-{}.html", uuid::Uuid::new_v4()));
        let (rows, _) = export_context_data(&path, &two_column_data(), ContextExportFormat::Html, &Default::default(), &[], &ExportExtras::default()).unwrap();
        assert_eq!(rows, 2);
        let html = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(html.starts_with("<!DOCTYPE html>") && html.trim_end().ends_with("</html>"), "{html}");
        assert!(html.contains("<meta charset=\"utf-8\">") && html.contains("<title>orders</title>"));
        assert!(html.contains("<th>id</th><th>note &lt;b&gt;</th>"), "{html}");
        assert!(html.contains("<td>a &amp; &lt;i&gt;b&lt;/i&gt;</td>"), "{html}");
        assert!(html.contains("<td class=\"null\">NULL</td>"), "a NULL is marked, not an empty text");
        assert_eq!(html.matches("<tr>").count(), 3, "the header row and two rows");
        assert!(!html.contains("<script"));
        assert_eq!(ContextExportFormat::ALL.iter().find(|(format, _)| *format == ContextExportFormat::Html).map(|(_, label)| *label), Some("HTML"));
    }

    #[test]
    fn xlsx_export_adds_the_sql_sheet_and_writes_the_comments_as_headers() {
        let data = two_column_data();
        let extras = ExportExtras { sql: Some("SELECT id, note FROM orders".into()), headers: Some(vec!["Order number".into(), "Customer's note".into()]) };
        let path = std::env::temp_dir().join(format!("tablex-export-{}.xlsx", uuid::Uuid::new_v4()));
        let (rows, _) = export_context_data(&path, &data, ContextExportFormat::Xlsx, &Default::default(), &[], &extras).unwrap();
        assert_eq!(rows, 2);
        let (names, strings) = sheet_names_and_strings(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(names, ["orders", "SQL"]);
        for text in ["Order number", "Customer&apos;s note", "SELECT id, note FROM orders"] {
            assert!(strings.contains(text) || strings.contains(&text.replace("&apos;", "'")), "{text} in {strings}");
        }
        assert!(!strings.contains(">id<"), "the comment replaces the column name");
        // Headers alone leave one sheet; neither option is the export as it was.
        let headers_only = ExportExtras { sql: None, headers: extras.headers.clone() };
        let (_, _) = export_context_data(&path, &data, ContextExportFormat::Xlsx, &Default::default(), &[], &headers_only).unwrap();
        let (names, strings) = sheet_names_and_strings(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(strings.contains("Order number"));
        // A header list of another length is not used (the names stay).
        let wrong = ExportExtras { sql: None, headers: Some(vec!["only one".into()]) };
        export_context_data(&path, &data, ContextExportFormat::Xlsx, &Default::default(), &[], &wrong).unwrap();
        assert!(sheet_names_and_strings(&path).1.contains(">id<"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_long_text_cell_and_a_long_script_are_cut_for_xlsx_instead_of_failing_the_export() {
        use super::super::copy::{CopyCell, CopyData, SqlTarget};
        let long = "ü".repeat(40_000);
        let data = CopyData { columns: vec!["doc".into()], rows: vec![vec![CopyCell::new(&long, "text", false)]], table: "docs".into(), schema: None, key_column: None, keys: vec![], target: SqlTarget::POSTGRES };
        for extras in [ExportExtras::default(), ExportExtras { sql: Some(format!("SELECT '{long}'")), headers: None }] {
            let path = std::env::temp_dir().join(format!("tablex-export-{}.xlsx", uuid::Uuid::new_v4()));
            let (rows, _) = export_context_data(&path, &data, ContextExportFormat::Xlsx, &Default::default(), &[], &extras).unwrap();
            assert_eq!(rows, 1);
            let (_, strings) = sheet_names_and_strings(&path);
            std::fs::remove_file(&path).unwrap();
            // The data cell is cut at the limit; the statement (when asked for) at the limit too.
            let expected = 32_767 + if extras.sql.is_some() { 32_767 - "SELECT '".len() } else { 0 };
            assert_eq!(strings.matches('ü').count(), expected);
        }
    }

    #[test]
    fn the_result_sets_of_a_run_are_the_sheets_of_one_workbook_with_their_statements() {
        use crate::script_run::{ResultPage, ScriptResult, ScriptTab, ScriptView, StatementReport, StatementStatus};
        let source = |values: &[i64]| {
            let schema = std::sync::Arc::new(arrow_schema::Schema::new(vec![arrow_schema::Field::new("n", arrow_schema::DataType::Int64, true)]));
            let column = std::sync::Arc::new(arrow_array::Int64Array::from(values.iter().map(|value| (*value >= 0).then_some(*value)).collect::<Vec<_>>())) as arrow_array::ArrayRef;
            crate::grid_arrow::ArrowGridSource::new(vec![std::sync::Arc::new(arrow_array::RecordBatch::try_new(schema, vec![column]).unwrap())])
        };
        let report = |sql: &str, result: Option<usize>| StatementReport {
            range: 0..sql.len(),
            sql: sql.into(),
            status: StatementStatus::Ok,
            rows: None,
            affected: None,
            duration: None,
            result,
            rows_not_kept: false,
        };
        let view = ScriptView {
            // A statement without a result set sits between the two that have one.
            reports: vec![report("SELECT 1", Some(0)), report("SET x = 1", None), report("SELECT n FROM t", Some(1))],
            results: vec![
                ScriptResult { statement: 0, source: source(&[1]), page: ResultPage::default(), pinned: vec![] },
                ScriptResult { statement: 2, source: source(&[5, -1]), page: ResultPage::default(), pinned: vec![] },
            ],
            shown: ScriptTab::Result(0),
            tabs: vec![],
            summary: "".into(),
        };
        let (sheets, statements) = script_workbook(&view, true);
        assert_eq!(sheets.iter().map(|sheet| sheet.name.as_str()).collect::<Vec<_>>(), ["Result 1", "Result 2"]);
        assert_eq!(sheets[1].rows, vec![vec![Some("5".into())], vec![None]], "a NULL is a blank cell");
        assert_eq!(statements, [("Result 1".to_string(), "SELECT 1".to_string()), ("Result 2".to_string(), "SELECT n FROM t".to_string())]);
        assert!(script_workbook(&view, false).1.is_empty(), "no statements without the option");
        let path = std::env::temp_dir().join(format!("tablex-export-{}.xlsx", uuid::Uuid::new_v4()));
        assert_eq!(super::super::xlsx_book::write_workbook(&path, &sheets, &statements).unwrap(), 3);
        let (names, strings) = sheet_names_and_strings(&path);
        std::fs::remove_file(path).unwrap();
        assert_eq!(names, ["Result 1", "Result 2", "SQL"]);
        assert!(strings.contains("SELECT n FROM t"));
    }
}
