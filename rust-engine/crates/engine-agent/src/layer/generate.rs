//! `generate_code`: a table or view written as a type of a programming language, from the columns
//! the driver describes, with the templates tablex ships (see [`crate::codegen`], which the app's
//! Generate Code dialog uses too). The user's own edits of those templates, kept by the app, are not
//! read.

use super::*;
use crate::codegen::{self, Column, Table};

impl ToolLayer {
    pub(super) fn generate_code(
        &self,
        request: GenerateCodeRequest,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<GenerateCodeResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let (info, access) = self.authorize(ToolName::GenerateCode, &request.connection_id)?;
        let slot = self.open_slot(&info, trace)?;
        match slot.info.language {
            Language::Sql => {}
            Language::Redis => {
                return Err(AgentError::Unsupported(
                    "generate_code is not applicable to Redis: keys have no columns to write as a type".into(),
                ))
            }
            Language::Mongo => {
                return Err(AgentError::Unsupported(
                    "generate_code is not applicable to MongoDB: a collection declares no columns (get_schema_context shows the fields found in a sample of its documents)".into(),
                ))
            }
            Language::Other => Self::require_sql(&slot, ToolName::GenerateCode)?,
        }
        if request.table.trim().is_empty() {
            return Err(AgentError::invalid("`table` is the table or view; list_tables names them"));
        }
        let (database, schema) = self.resolve_namespace(&slot, request.database.clone(), request.schema.clone())?;
        let schema = schema.filter(|_| slot.info.supports_schemas);
        trace.statement = Some(format!("{} as {}", clean_name(&request.table, MAX_NAME_CHARS), request.language.id()));
        let comment = self.table_comment(&slot, &database, &schema, &request.table);
        let mut description = slot.session.describe_table(&TableRef { database: database.clone(), schema: schema.clone(), name: request.table.clone() })?;
        crate::dynamodb::keep_allowed(slot.info.kind, access, &mut description);
        description.sanitize_with(&slot.masks);
        if description.columns.is_empty() {
            return Err(AgentError::Unsupported(format!(
                "`{}` has no columns the driver can describe, so there is no type to write",
                clean_name(&request.table, MAX_NAME_CHARS)
            )));
        }
        let table = Table {
            schema: schema.or(database).unwrap_or_default(),
            name: description.name.clone(),
            comment,
            columns: description
                .columns
                .iter()
                .map(|column| Column {
                    name: column.name.clone(),
                    data_type: column.data_type.clone(),
                    nullable: column.nullable,
                    primary_key: column.primary_key,
                    comment: column.comment.clone(),
                })
                .collect(),
        };
        let naming = request.naming.unwrap_or_default();
        let code = codegen::render(&table, slot.info.kind, request.language, naming, codegen::template_for(request.language))
            .map_err(|error| AgentError::Internal(format!("the shipped template of {} does not render: {error}", request.language.id())))?;
        let cut = truncate_text(&code, self.limits.max_result_bytes);
        let type_name = codegen::type_name_of(request.language, &table.name);
        Ok(GenerateCodeResult {
            language: request.language,
            file_name: format!("{type_name}.{}", request.language.extension()),
            type_name,
            columns: table.columns.len(),
            truncated: cut.is_some(),
            code: cut.unwrap_or(code),
        })
    }

    /// The comment of the table or view as the navigator lists it (the app's dialog writes it above the type).
    fn table_comment(&self, slot: &OpenSession, database: &Option<String>, schema: &Option<String>, name: &str) -> Option<String> {
        let page = slot
            .session
            .list_nodes(
                NodeLevel::Tables,
                &NodeQuery { database: database.clone(), schema: schema.clone(), filter: Some(name.to_owned()), cursor: None, limit: 200 },
            )
            .ok()?;
        let node = page.nodes.into_iter().find(|node| node.name == name)?;
        let comment = clean(&slot.masks.redact(&node.comment?), crate::sanitize::MAX_COMMENT_CHARS);
        (!comment.is_empty()).then_some(comment)
    }
}
