use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use termcolor::{Color, ColorSpec};

use crate::{algo::Algorithm, utils::CanonicalPath};

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum EntryStatus {
    Ok,
    VerificationError,
    Missing,
    Unknown,
}

impl EntryStatus {
    pub fn short_name(&self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::VerificationError => "FAIL",
            Self::Missing => "MISS",
            Self::Unknown => "UNKN",
        }
    }

    pub fn long_name(&self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::VerificationError => "Checksum mismatch",
            Self::Missing => "Missing",
            Self::Unknown => "Unknown (not in the catalog)",
        }
    }

    fn json_name(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::VerificationError => "fail",
            Self::Missing => "missing",
            Self::Unknown => "unknown",
        }
    }

    /// Problems sort first, in order of severity.
    fn sort_rank(&self) -> u8 {
        match self {
            Self::VerificationError => 0,
            Self::Missing => 1,
            Self::Unknown => 2,
            Self::Ok => 3,
        }
    }
}

/// The catalog hash and the hash of the file on disk, for a mismatch.
pub struct HashPair {
    pub expected: Vec<u8>,
    pub actual: Vec<u8>,
}

pub struct ReportEntry {
    path: Arc<CanonicalPath<PathBuf>>,
    processed_size: u64,
    status: EntryStatus,
    hashes: Option<HashPair>,
}

impl ReportEntry {
    pub fn new(
        path: Arc<CanonicalPath<PathBuf>>,
        processed_size: u64,
        status: EntryStatus,
    ) -> Self {
        Self {
            path,
            processed_size,
            status,
            hashes: None,
        }
    }

    pub fn with_hashes(mut self, expected: Vec<u8>, actual: Vec<u8>) -> Self {
        self.hashes = Some(HashPair { expected, actual });
        self
    }

    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    pub fn canonical_path(&self) -> &CanonicalPath<PathBuf> {
        &self.path
    }

    pub fn processed_size(&self) -> u64 {
        self.processed_size
    }

    pub fn status(&self) -> &EntryStatus {
        &self.status
    }

    pub fn hashes(&self) -> Option<&HashPair> {
        self.hashes.as_ref()
    }
}

#[derive(Default)]
pub struct Counts {
    pub ok: usize,
    pub failed: usize,
    pub missing: usize,
    pub unknown: usize,
}

impl Counts {
    pub fn cataloged(&self) -> usize {
        self.ok + self.failed + self.missing
    }

    pub fn total(&self) -> usize {
        self.cataloged() + self.unknown
    }
}

pub trait ReportFormatter {
    fn format(
        &mut self,
        report: &VerificationReport,
        elapsed: std::time::Duration,
        writer: &mut dyn termcolor::WriteColor,
    ) -> anyhow::Result<()>;
}

pub fn output_status_line(
    writer: &mut dyn termcolor::WriteColor,
    path: &str,
    status: &EntryStatus,
) -> anyhow::Result<()> {
    write!(writer, "[")?;

    let mut spec = ColorSpec::new();
    match status {
        EntryStatus::Ok => {}
        EntryStatus::VerificationError => {
            spec.set_fg(Some(Color::Black)).set_bg(Some(Color::Red));
        }
        EntryStatus::Missing => {
            spec.set_fg(Some(Color::Red));
        }
        EntryStatus::Unknown => {
            spec.set_fg(Some(Color::Yellow));
        }
    }
    writer.set_color(&spec)?;
    write!(writer, "{}", status.short_name())?;
    writer.reset()?;
    writeln!(writer, "] {path}")?;
    Ok(())
}

fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        format!("{count} {word}")
    } else {
        format!("{count} {word}s")
    }
}

/// Tells the user which command handles the problems that were found.
pub fn next_step_hint(counts: &Counts) -> Option<String> {
    let mut steps = Vec::new();
    if counts.failed + counts.missing > 0 {
        steps.push("run `ratify update` to review changed and missing files");
    }
    if counts.unknown > 0 {
        steps.push("run `ratify append` to add unknown files");
    }
    if steps.is_empty() {
        None
    } else {
        Some(format!("Next: {}.", steps.join("; ")))
    }
}

pub struct PlainFormatter {
    pub existence_only: bool,
}

impl ReportFormatter for PlainFormatter {
    fn format(
        &mut self,
        report: &VerificationReport,
        elapsed: std::time::Duration,
        writer: &mut dyn termcolor::WriteColor,
    ) -> anyhow::Result<()> {
        for entry in report.problems() {
            output_status_line(writer, &report.display_path(entry.path()), entry.status())?;
        }

        let counts = report.counts();
        writeln!(
            writer,
            "{} checked: {} OK",
            plural(counts.cataloged(), "cataloged file"),
            counts.ok
        )?;
        writer.set_color(ColorSpec::new().set_fg(Some(Color::Red)))?;
        if counts.failed > 0 {
            writeln!(writer, "{} Failed verification", counts.failed)?;
        }
        if counts.missing > 0 {
            writeln!(writer, "{} Missing", counts.missing)?;
        }
        writer.set_color(ColorSpec::new().set_fg(Some(Color::Yellow)))?;
        if counts.unknown > 0 {
            writeln!(writer, "{} Unknown (not in the catalog)", counts.unknown)?;
        }
        writer.reset()?;

        if !self.existence_only {
            let mut bw = (report.total_size as f64) / elapsed.as_secs_f64();
            if !bw.is_finite() {
                bw = 0.0;
            }
            writer.set_color(
                ColorSpec::new()
                    .set_fg(Some(Color::Black))
                    .set_intense(true),
            )?;
            writeln!(
                writer,
                "{} done in {elapsed:.2?} ({:.02} MB/sec)",
                human_bytes::human_bytes(report.total_size as f64),
                bw / 1_000_000.0,
            )?;
            writer.reset()?;
        }

        if let Some(hint) = next_step_hint(&counts) {
            writer.set_color(ColorSpec::new().set_fg(Some(Color::Cyan)))?;
            writeln!(writer, "{hint}")?;
            writer.reset()?;
        }

        Ok(())
    }
}

pub struct JsonFormatter;

impl ReportFormatter for JsonFormatter {
    fn format(
        &mut self,
        report: &VerificationReport,
        _elapsed: std::time::Duration,
        writer: &mut dyn termcolor::WriteColor,
    ) -> anyhow::Result<()> {
        let failed: Vec<_> = report
            .problems()
            .map(|entry| {
                serde_json::json!({
                    "path": entry.path(),
                    "status": entry.status().json_name(),
                })
            })
            .collect();
        let counts = report.counts();
        let json_report = serde_json::json!({
            "root": report.root,
            "catalog": report.catalog_path,
            "algo": report.algo,
            "processed": report.entries.len(),
            "total_size": report.total_size,
            "counts": {
                "ok": counts.ok,
                "fail": counts.failed,
                "missing": counts.missing,
                "unknown": counts.unknown,
            },
            "failed": failed,
        });
        serde_json::to_writer_pretty(&mut *writer, &json_report)
            .context("Failed serializing report")?;
        writeln!(writer)?;
        Ok(())
    }
}

pub struct VerificationReport {
    total_size: u64,
    entries: Vec<ReportEntry>,
    root: PathBuf,
    catalog_path: PathBuf,
    algo: Option<Algorithm>,
}

impl VerificationReport {
    /// Adds the files that are not in the catalog, records where the catalog
    /// is, and sorts the entries: problems first, then by path.
    pub(crate) fn finalize(
        &mut self,
        root: &Path,
        catalog_path: &Path,
        algo: Algorithm,
        mut all_paths: HashSet<CanonicalPath<PathBuf>>,
    ) {
        for entry in self.entries.iter() {
            all_paths.remove(entry.canonical_path());
        }

        self.entries.extend(
            all_paths
                .into_iter()
                .map(|path| ReportEntry::new(Arc::new(path), 0, EntryStatus::Unknown)),
        );
        self.entries.sort_by(|a, b| {
            (a.status.sort_rank(), a.path()).cmp(&(b.status.sort_rank(), b.path()))
        });

        self.root = root.to_owned();
        self.catalog_path = catalog_path.to_owned();
        self.algo = Some(algo);
    }

    pub fn entries(&self) -> &[ReportEntry] {
        &self.entries
    }

    pub fn problems(&self) -> impl Iterator<Item = &ReportEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.status != EntryStatus::Ok)
    }

    pub fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for entry in &self.entries {
            match entry.status {
                EntryStatus::Ok => counts.ok += 1,
                EntryStatus::VerificationError => counts.failed += 1,
                EntryStatus::Missing => counts.missing += 1,
                EntryStatus::Unknown => counts.unknown += 1,
            }
        }
        counts
    }

    /// Shows `path` relative to the catalog root.
    pub fn display_path(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    pub(crate) fn result(&self, allow_unknown: bool) -> Result<(), anyhow::Error> {
        let counts = self.counts();
        if counts.failed > 0 {
            anyhow::bail!(crate::errors::Error::Failed);
        }
        if counts.missing > 0 {
            anyhow::bail!(crate::errors::Error::Missing);
        }
        if counts.unknown > 0 && !allow_unknown {
            anyhow::bail!(crate::errors::Error::Unknown);
        }
        Ok(())
    }
}

impl FromIterator<ReportEntry> for VerificationReport {
    fn from_iter<T: IntoIterator<Item = ReportEntry>>(iter: T) -> Self {
        let mut total_size = 0;
        let entries = iter
            .into_iter()
            .inspect(|entry| total_size += entry.processed_size)
            .collect();
        Self {
            entries,
            total_size,
            root: PathBuf::new(),
            catalog_path: PathBuf::new(),
            algo: None,
        }
    }
}
