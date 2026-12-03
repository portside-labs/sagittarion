//! Saving results to files, and copying rows in other formats.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use sag_core::export::{self, ExportFormat, ExportSpec};
use sag_core::{Dialect, ResultSet, Snapshot, TableRef};

use crate::grid_model::RowView;
use crate::task::Task;

/// Which rows to write, in order.
#[derive(Clone)]
pub enum Rows {
    All,
    View(RowView),
    List(Vec<u64>),
}

impl Rows {
    pub fn iter<'a>(&'a self, snap: &'a Snapshot) -> Box<dyn Iterator<Item = u64> + 'a> {
        match self {
            Rows::All => Box::new(0..snap.rows),
            Rows::View(v) => Box::new((0..v.row_count(snap.rows)).map(|r| v.map(r)).filter(move |&r| r < snap.rows)),
            Rows::List(l) => Box::new(l.iter().copied().filter(move |&r| r < snap.rows)),
        }
    }
}

pub struct ExportJob {
    pub rs: Arc<ResultSet>,
    pub columns: Vec<usize>,
    pub rows: Rows,
    pub format: ExportFormat,
    pub table: TableRef,
    pub dialect: Dialect,
    pub file_stem: String,
}

/// Asks for a file name, then writes the rows there (off the UI thread). `Ok(None)` when the user cancelled.
pub fn to_file(ctx: &egui::Context, job: ExportJob) -> Task<Option<(PathBuf, u64)>> {
    Task::spawn(ctx, async move {
        let ext = job.format.extension();
        let Some(handle) = rfd::AsyncFileDialog::new()
            .set_title("Export results")
            .set_file_name(format!("{}.{ext}", sanitize(&job.file_stem)))
            .add_filter(job.format.label(), &[ext])
            .save_file()
            .await
        else {
            return Ok(None);
        };
        let path = handle.path().to_path_buf();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(PathBuf, u64)>> {
            let snap = job.rs.snapshot();
            let file = std::fs::File::create(&path)?;
            let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
            let spec = ExportSpec {
                format: job.format,
                columns: &job.rs.columns,
                column_indices: &job.columns,
                header: true,
                table: job.table.clone(),
                dialect: job.dialect,
            };
            let n = export::write(&mut out, &spec, &snap, job.rows.iter(&snap))?;
            out.flush()?;
            Ok(Some((path, n)))
        })
        .await?
    })
}

/// The rows as text in `format`, for the clipboard.
pub fn to_text(
    rs: &ResultSet,
    columns: &[usize],
    rows: &Rows,
    format: ExportFormat,
    table: TableRef,
    dialect: Dialect,
) -> String {
    let snap = rs.snapshot();
    let spec = ExportSpec { format, columns: &rs.columns, column_indices: columns, header: true, table, dialect };
    export::to_string(&spec, &snap, rows.iter(&snap))
}

fn sanitize(s: &str) -> String {
    let t: String =
        s.chars().map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).take(60).collect();
    if t.trim_matches('_').is_empty() { "results".into() } else { t }
}
