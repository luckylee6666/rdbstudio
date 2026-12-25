//! Read-only schema documentation / Data Dictionary generator (Markdown & printable HTML).

use crate::db::design::{self, TableDescription};
use crate::db::io::export_destination;
use crate::db::meta;
use crate::db::pool::DbPool;
use crate::db::schema_objects::{self, SchemaObject};
use crate::error::{AppError, AppResult};
use crate::model::TreeEntry;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

const MAX_DICTIONARY_TABLES: usize = 300;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DictionaryFormat {
    Markdown,
    Html,
}

#[derive(Debug, Clone, Serialize)]
pub struct DictionaryReport {
    pub tables_documented: usize,
    pub views_documented: usize,
    pub objects_documented: usize,
    pub bytes: u64,
    pub elapsed_ms: u64,
}

pub async fn export_data_dictionary(
    pool: &DbPool,
    schema: Option<&str>,
    format: DictionaryFormat,
    path: &str,
) -> AppResult<DictionaryReport> {
    if !pool.driver().is_relational() {
        return crate::db::relational_only("Data dictionary export");
    }
    let start = std::time::Instant::now();
    let destination = export_destination(pool, Path::new(path)).await?;
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::msg("export path has no parent directory"))?;

    let server_version = meta::server_version(pool)
        .await
        .unwrap_or_else(|_| format!("{:?}", pool.driver()));
    let entries = meta::list_tables(pool, schema).await?;
    let views: Vec<TreeEntry> = entries
        .iter()
        .filter(|e| e.kind == "view")
        .cloned()
        .collect();
    let table_names: Vec<String> = entries
        .into_iter()
        .filter(|e| e.kind == "table")
        .take(MAX_DICTIONARY_TABLES)
        .map(|e| e.name)
        .collect();

    let mut tables = Vec::with_capacity(table_names.len());
    for name in &table_names {
        if let Ok(desc) = design::describe(pool, schema, name).await {
            tables.push(desc);
        }
    }
    let objects = schema_objects::list(pool, schema)
        .await
        .map(|r| r.objects)
        .unwrap_or_default();

    let schema_label = schema
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("main");
    let generated_at = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string();

    let content = match format {
        DictionaryFormat::Markdown => {
            render_markdown(schema_label, &server_version, &generated_at, &tables, &views, &objects)
        }
        DictionaryFormat::Html => {
            render_html(schema_label, &server_version, &generated_at, &tables, &views, &objects)
        }
    };

    let mut staged = tempfile::Builder::new()
        .prefix(".rdbstudio-dict-")
        .tempfile_in(parent)?;
    staged.write_all(content.as_bytes())?;
    staged.flush()?;
    staged.as_file().sync_all()?;
    let bytes = content.len() as u64;
    staged
        .persist(&destination)
        .map_err(|e| AppError::msg(format!("failed to save data dictionary: {}", e.error)))?;

    Ok(DictionaryReport {
        tables_documented: tables.len(),
        views_documented: views.len(),
        objects_documented: objects.len(),
        bytes,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

fn md_escape(s: &str) -> String {
    s.replace('|', "\\|").replace('\r', "").replace('\n', "<br/>")
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_markdown(
    schema_label: &str,
    server_version: &str,
    generated_at: &str,
    tables: &[TableDescription],
    views: &[TreeEntry],
    objects: &[SchemaObject],
) -> String {
    let mut out = String::with_capacity(8192);
    out.push_str(&format!("# Data Dictionary — `{schema_label}`\n\n"));
    out.push_str(&format!(
        "- **Server**: {server_version}\n- **Generated**: {generated_at}\n- **Tables**: {} · **Views**: {} · **Other Objects**: {}\n\n",
        tables.len(),
        views.len(),
        objects.len()
    ));

    if !tables.is_empty() {
        out.push_str("## Table of Contents\n\n");
        for t in tables {
            let note = t
                .comment
                .as_deref()
                .filter(|c| !c.is_empty())
                .map(|c| format!(" — {}", c.replace('\n', " ")))
                .unwrap_or_default();
            out.push_str(&format!("- `{}` ({} cols){note}\n", t.name, t.columns.len()));
        }
        out.push('\n');
    }

    for t in tables {
        out.push_str(&format!("## `{}`\n\n", t.name));
        if let Some(comment) = t.comment.as_deref().filter(|c| !c.is_empty()) {
            out.push_str(&format!("> {}\n\n", comment.replace('\n', "\n> ")));
        }
        if let Some(est) = t.row_estimate {
            out.push_str(&format!("Estimated rows: ~{est}\n\n"));
        }
        out.push_str("| # | Column | Type | Nullable | Default | Flags | Comment |\n");
        out.push_str("|---:|---|---|---:|---|---|---|\n");
        for (i, c) in t.columns.iter().enumerate() {
            let mut flags = Vec::new();
            if c.is_primary_key {
                flags.push("PK");
            }
            if c.is_auto_increment {
                flags.push("AUTO");
            }
            if c.is_identity {
                flags.push("IDENTITY");
            }
            if t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name)) {
                flags.push("FK");
            }
            out.push_str(&format!(
                "| {} | `{}` | `{}` | {} | {} | {} | {} |\n",
                i + 1,
                md_escape(&c.name),
                md_escape(&c.data_type),
                if c.nullable { "YES" } else { "NO" },
                c.default
                    .as_deref()
                    .map(|d| format!("`{}`", md_escape(d)))
                    .unwrap_or_else(|| "—".into()),
                if flags.is_empty() {
                    "—".into()
                } else {
                    flags.join(", ")
                },
                c.comment
                    .as_deref()
                    .map(md_escape)
                    .unwrap_or_default()
            ));
        }
        out.push('\n');

        if !t.primary_key.is_empty() {
            out.push_str(&format!(
                "**Primary Key**: `{}`\n\n",
                t.primary_key.join("`, `")
            ));
        }

        if !t.foreign_keys.is_empty() {
            out.push_str("### Foreign Keys\n\n");
            out.push_str("| Constraint | Columns | References | On Update | On Delete |\n");
            out.push_str("|---|---|---|---|---|\n");
            for fk in &t.foreign_keys {
                let ref_tbl = match fk.referenced_schema.as_deref().filter(|s| !s.is_empty()) {
                    Some(s) => format!("{s}.{}", fk.referenced_table),
                    None => fk.referenced_table.clone(),
                };
                out.push_str(&format!(
                    "| `{}` | `{}` | `{}` (`{}`) | {} | {} |\n",
                    md_escape(&fk.name),
                    md_escape(&fk.columns.join(", ")),
                    md_escape(&ref_tbl),
                    md_escape(&fk.referenced_columns.join(", ")),
                    fk.on_update.as_deref().unwrap_or("—"),
                    fk.on_delete.as_deref().unwrap_or("—"),
                ));
            }
            out.push('\n');
        }

        if !t.indexes.is_empty() {
            out.push_str("### Indexes\n\n");
            out.push_str("| Name | Columns | Unique | Method |\n");
            out.push_str("|---|---|---|---|\n");
            for ix in &t.indexes {
                out.push_str(&format!(
                    "| `{}` | `{}` | {} | {} |\n",
                    md_escape(&ix.name),
                    md_escape(&ix.columns.join(", ")),
                    if ix.is_primary {
                        "PRIMARY"
                    } else if ix.is_unique {
                        "UNIQUE"
                    } else {
                        "NO"
                    },
                    ix.method.as_deref().unwrap_or("—")
                ));
            }
            out.push('\n');
        }

        if !t.check_constraints.is_empty() {
            out.push_str("### Check Constraints\n\n");
            for chk in &t.check_constraints {
                out.push_str(&format!("- `{}`: `{}`\n", chk.name, chk.definition));
            }
            out.push('\n');
        }
    }

    if !views.is_empty() {
        out.push_str("## Views\n\n");
        for v in views {
            out.push_str(&format!("- `{}`\n", v.name));
        }
        out.push('\n');
    }

    if !objects.is_empty() {
        out.push_str("## Other Schema Objects\n\n");
        out.push_str("| Kind | Name | Table |\n|---|---|---|\n");
        for o in objects {
            out.push_str(&format!(
                "| {} | `{}` | {} |\n",
                md_escape(&o.kind),
                md_escape(&o.name),
                o.table
                    .as_deref()
                    .map(|t| format!("`{}`", md_escape(t)))
                    .unwrap_or_else(|| "—".into())
            ));
        }
        out.push('\n');
    }

    out
}

fn render_html(
    schema_label: &str,
    server_version: &str,
    generated_at: &str,
    tables: &[TableDescription],
    views: &[TreeEntry],
    objects: &[SchemaObject],
) -> String {
    let mut out = String::with_capacity(12 * 1024);
    out.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"UTF-8\"/>");
    out.push_str(&format!(
        "<title>Data Dictionary — {}</title>",
        html_escape(schema_label)
    ));
    out.push_str(HTML_CSS);
    out.push_str("</head><body><main>");
    out.push_str(&format!(
        "<header><h1>Data Dictionary — <code>{}</code></h1>\
        <p class=\"meta\">{} · Generated {} · {} tables · {} views · {} objects</p></header>",
        html_escape(schema_label),
        html_escape(server_version),
        html_escape(generated_at),
        tables.len(),
        views.len(),
        objects.len()
    ));

    if !tables.is_empty() {
        out.push_str("<nav class=\"toc\"><h2>Tables</h2><ul>");
        for (idx, t) in tables.iter().enumerate() {
            out.push_str(&format!(
                "<li><a href=\"#tbl-{idx}\"><code>{}</code></a> <span class=\"muted\">({})</span></li>",
                html_escape(&t.name),
                t.columns.len()
            ));
        }
        out.push_str("</ul></nav>");
    }

    for (idx, t) in tables.iter().enumerate() {
        out.push_str(&format!(
            "<section class=\"tbl\" id=\"tbl-{idx}\"><h2><code>{}</code></h2>",
            html_escape(&t.name)
        ));
        if let Some(comment) = t.comment.as_deref().filter(|c| !c.is_empty()) {
            out.push_str(&format!("<p class=\"comment\">{}</p>", html_escape(comment)));
        }
        out.push_str("<table><thead><tr><th>#</th><th>Column</th><th>Type</th><th>Nullable</th><th>Default</th><th>Flags</th><th>Comment</th></tr></thead><tbody>");
        for (i, c) in t.columns.iter().enumerate() {
            let mut flags = Vec::new();
            if c.is_primary_key {
                flags.push("<span class=\"badge pk\">PK</span>");
            }
            if t.foreign_keys.iter().any(|fk| fk.columns.contains(&c.name)) {
                flags.push("<span class=\"badge fk\">FK</span>");
            }
            if c.is_auto_increment {
                flags.push("<span class=\"badge\">AUTO</span>");
            }
            out.push_str(&format!(
                "<tr><td class=\"num\">{}</td><td><code>{}</code></td><td><code class=\"ty\">{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                i + 1,
                html_escape(&c.name),
                html_escape(&c.data_type),
                if c.nullable { "NULL" } else { "<strong>NOT NULL</strong>" },
                c.default
                    .as_deref()
                    .map(|d| format!("<code>{}</code>", html_escape(d)))
                    .unwrap_or_else(|| "—".into()),
                flags.join(" "),
                c.comment.as_deref().map(html_escape).unwrap_or_default()
            ));
        }
        out.push_str("</tbody></table>");

        if !t.foreign_keys.is_empty() {
            out.push_str("<h3>Foreign Keys</h3><table><thead><tr><th>Constraint</th><th>Columns</th><th>References</th><th>On Update</th><th>On Delete</th></tr></thead><tbody>");
            for fk in &t.foreign_keys {
                let ref_tbl = match fk.referenced_schema.as_deref().filter(|s| !s.is_empty()) {
                    Some(s) => format!("{s}.{}", fk.referenced_table),
                    None => fk.referenced_table.clone(),
                };
                out.push_str(&format!(
                    "<tr><td><code>{}</code></td><td><code>{}</code></td><td><code>{}</code> (<code>{}</code>)</td><td>{}</td><td>{}</td></tr>",
                    html_escape(&fk.name),
                    html_escape(&fk.columns.join(", ")),
                    html_escape(&ref_tbl),
                    html_escape(&fk.referenced_columns.join(", ")),
                    html_escape(fk.on_update.as_deref().unwrap_or("—")),
                    html_escape(fk.on_delete.as_deref().unwrap_or("—")),
                ));
            }
            out.push_str("</tbody></table>");
        }

        if !t.indexes.is_empty() {
            out.push_str("<h3>Indexes</h3><table><thead><tr><th>Name</th><th>Columns</th><th>Unique</th><th>Method</th></tr></thead><tbody>");
            for ix in &t.indexes {
                out.push_str(&format!(
                    "<tr><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{}</td></tr>",
                    html_escape(&ix.name),
                    html_escape(&ix.columns.join(", ")),
                    if ix.is_primary {
                        "PRIMARY"
                    } else if ix.is_unique {
                        "UNIQUE"
                    } else {
                        "NO"
                    },
                    html_escape(ix.method.as_deref().unwrap_or("—")),
                ));
            }
            out.push_str("</tbody></table>");
        }
        out.push_str("</section>");
    }

    if !views.is_empty() {
        out.push_str("<section class=\"tbl\"><h2>Views</h2><ul>");
        for v in views {
            out.push_str(&format!("<li><code>{}</code></li>", html_escape(&v.name)));
        }
        out.push_str("</ul></section>");
    }

    if !objects.is_empty() {
        out.push_str("<section class=\"tbl\"><h2>Other Schema Objects</h2><table><thead><tr><th>Kind</th><th>Name</th><th>Table</th></tr></thead><tbody>");
        for o in objects {
            out.push_str(&format!(
                "<tr><td>{}</td><td><code>{}</code></td><td>{}</td></tr>",
                html_escape(&o.kind),
                html_escape(&o.name),
                o.table
                    .as_deref()
                    .map(|t| format!("<code>{}</code>", html_escape(t)))
                    .unwrap_or_else(|| "—".into())
            ));
        }
        out.push_str("</tbody></table></section>");
    }

    out.push_str("</main></body></html>");
    out
}

const HTML_CSS: &str = r#"<style>
:root { color-scheme: light; }
body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; color: #0f172a; background: #fff; margin: 0; padding: 32px; line-height: 1.5; font-size: 13px; }
main { max-width: 1080px; margin: 0 auto; }
header { border-bottom: 2px solid #e2e8f0; padding-bottom: 14px; margin-bottom: 24px; }
h1 { margin: 0 0 6px; font-size: 22px; }
h2 { font-size: 16px; margin: 24px 0 8px; }
h3 { font-size: 13px; margin: 14px 0 6px; color: #475569; text-transform: uppercase; letter-spacing: .04em; }
.meta { margin: 0; color: #64748b; font-size: 12px; }
.comment { margin: 4px 0 10px; color: #475569; }
.toc ul { columns: 3; column-gap: 24px; padding-left: 18px; }
.toc a { color: #0284c7; text-decoration: none; }
.muted { color: #94a3b8; font-size: 11px; }
table { width: 100%; border-collapse: collapse; margin-bottom: 12px; font-size: 12px; }
th, td { border: 1px solid #e2e8f0; padding: 6px 8px; text-align: left; vertical-align: top; }
th { background: #f8fafc; font-weight: 600; color: #334155; }
td.num { text-align: right; color: #64748b; width: 32px; }
code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 11.5px; }
code.ty { color: #0369a1; }
.badge { display: inline-block; padding: 1px 5px; border-radius: 4px; font-size: 10px; font-weight: 600; background: #e2e8f0; color: #334155; margin-right: 3px; }
.badge.pk { background: #dbeafe; color: #1d4ed8; }
.badge.fk { background: #dcfce7; color: #15803d; }
.tbl { page-break-inside: avoid; margin-bottom: 24px; }
@media print { body { padding: 12px; } .toc { page-break-after: always; } }
</style>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sqlite_data_dictionary_exports_markdown_and_safe_html() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE parents (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE \"child<script>\" (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parents(id) ON DELETE CASCADE, note TEXT DEFAULT 'ok')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("CREATE INDEX idx_child_parent ON \"child<script>\" (parent_id)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE VIEW v_parents AS SELECT id, title FROM parents")
            .execute(&pool)
            .await
            .unwrap();

        let db = DbPool::Sqlite(pool);
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("dict.md");
        let html_path = dir.path().join("dict.html");

        let md_rep = export_data_dictionary(
            &db,
            None,
            DictionaryFormat::Markdown,
            md_path.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(md_rep.tables_documented, 2);
        assert_eq!(md_rep.views_documented, 1);
        let md = std::fs::read_to_string(&md_path).unwrap();
        assert!(md.contains("# Data Dictionary"));
        assert!(md.contains("`parents`"));
        assert!(md.contains("idx_child_parent"));
        assert!(md.contains("`v_parents`"));

        let html_rep = export_data_dictionary(
            &db,
            None,
            DictionaryFormat::Html,
            html_path.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(html_rep.tables_documented, 2);
        let html = std::fs::read_to_string(&html_path).unwrap();
        assert!(html.contains("child&lt;script&gt;"));
        assert!(!html.contains("<script>"));
    }
}
