use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use anyhow::Context;
use termcolor::{Color, WriteColor};

use crate::{
    algo::Algorithm,
    ask_yes_no, catalog, load_and_verify_catalog, output,
    reporting::{self, EntryStatus, ReportEntry, VerificationReport},
    utils::{read_key, Key},
    AppendParams, UpdateParams,
};

#[derive(Debug, Clone, Copy, PartialEq)]
enum UpdateAction {
    Skip,
    Update,
    UpdateSubdirectory,
    UpdateAll,
    Quit,
}

/// The catalog changes that the user selected.
#[derive(Default)]
struct Changes<'a> {
    update: Vec<&'a ReportEntry>,
    remove_missing: Vec<&'a Path>,
    remove_ignored: Vec<&'a Path>,
    add: Vec<&'a Path>,
}

impl<'a> Changes<'a> {
    fn new(selected: impl IntoIterator<Item = &'a ReportEntry>, ignored: &'a [PathBuf]) -> Self {
        let mut changes = Self {
            remove_ignored: ignored.iter().map(PathBuf::as_path).collect(),
            ..Self::default()
        };
        for entry in selected {
            match entry.status() {
                EntryStatus::VerificationError => changes.update.push(entry),
                EntryStatus::Missing => changes.remove_missing.push(entry.path()),
                EntryStatus::Unknown => changes.add.push(entry.path()),
                EntryStatus::Ok => {}
            }
        }
        changes
    }

    fn is_empty(&self) -> bool {
        self.update.is_empty()
            && self.remove_missing.is_empty()
            && self.remove_ignored.is_empty()
            && self.add.is_empty()
    }

    fn summary(&self) -> String {
        let removed = self.remove_missing.len() + self.remove_ignored.len();
        format!(
            "{} updated, {removed} removed, {} added",
            self.update.len(),
            self.add.len()
        )
    }
}

fn explain_entry(writer: &mut dyn WriteColor, status: &EntryStatus) -> anyhow::Result<()> {
    let (color, text) = match status {
        EntryStatus::VerificationError => (
            Color::Red,
            "  Checksum mismatch. Update stores the new checksum.",
        ),
        EntryStatus::Missing => (
            Color::Red,
            "  File is missing. Update removes it from the catalog.",
        ),
        EntryStatus::Unknown => (
            Color::Yellow,
            "  File is not in the catalog. Update adds it.",
        ),
        EntryStatus::Ok => unreachable!("OK entries are never offered for update"),
    };
    output::print_colored(writer, color, false, text)
}

fn read_user_choice(
    writer: &mut dyn WriteColor,
    position: usize,
    total: usize,
) -> anyhow::Result<UpdateAction> {
    loop {
        output::write_colored(
            writer,
            Color::Cyan,
            false,
            &format!(
                "({position}/{total}) [S]kip [U]pdate [D]irectory [A]ll [Q]uit (default: Skip): "
            ),
        )?;
        let (action, echo) = match read_key()? {
            Key::Enter | Key::Char('s') => (UpdateAction::Skip, 's'),
            Key::Char('u') => (UpdateAction::Update, 'u'),
            Key::Char('d') => (UpdateAction::UpdateSubdirectory, 'd'),
            Key::Char('a') => (UpdateAction::UpdateAll, 'a'),
            Key::Char('q') | Key::Interrupt => (UpdateAction::Quit, 'q'),
            Key::Char(other) => {
                writeln!(writer, "{other}")?;
                output::print_colored(
                    writer,
                    Color::Yellow,
                    false,
                    "  Unknown choice. Press s, u, d, a, q or Enter.",
                )?;
                continue;
            }
        };
        writeln!(writer, "{echo}")?;
        return Ok(action);
    }
}

/// Asks about each problem entry. Returns `None` if the user quits.
fn select_interactively<'a>(
    report: &'a VerificationReport,
    writer: &mut dyn WriteColor,
) -> anyhow::Result<Option<Vec<&'a ReportEntry>>> {
    let actionable: Vec<&ReportEntry> = report.problems().collect();
    let mut selected = vec![false; actionable.len()];
    let mut selected_dirs = HashSet::new();

    for (index, entry) in actionable.iter().enumerate() {
        let parent = entry.path().parent();
        if selected_dirs.contains(&parent) {
            selected[index] = true;
            continue;
        }

        writeln!(writer)?;
        reporting::output_status_line(writer, &report.display_path(entry.path()), entry.status())?;
        explain_entry(writer, entry.status())?;

        match read_user_choice(writer, index + 1, actionable.len())? {
            UpdateAction::Skip => {}
            UpdateAction::Update => selected[index] = true,
            UpdateAction::UpdateSubdirectory => {
                selected_dirs.insert(parent);
                for (other_index, other) in actionable.iter().enumerate() {
                    if other.path().parent() == parent {
                        selected[other_index] = true;
                    }
                }
            }
            UpdateAction::UpdateAll => {
                selected[index..].fill(true);
                break;
            }
            UpdateAction::Quit => return Ok(None),
        }
    }

    Ok(Some(
        actionable
            .into_iter()
            .zip(selected)
            .filter_map(|(entry, selected)| selected.then_some(entry))
            .collect(),
    ))
}

fn print_group<'p>(
    writer: &mut dyn WriteColor,
    report: &VerificationReport,
    title: &str,
    paths: impl ExactSizeIterator<Item = &'p Path>,
) -> anyhow::Result<()> {
    if paths.len() == 0 {
        return Ok(());
    }
    output::print_colored(
        writer,
        Color::Green,
        false,
        &format!("  {title} ({}):", paths.len()),
    )?;
    for path in paths {
        writeln!(writer, "    {}", report.display_path(path))?;
    }
    Ok(())
}

fn confirm_changes(
    changes: &Changes,
    report: &VerificationReport,
    catalog_path: &Path,
    writer: &mut dyn WriteColor,
) -> anyhow::Result<bool> {
    output::print_colored(
        writer,
        Color::Green,
        true,
        &format!("\nPlanned changes to {}:", output::file_name(catalog_path)),
    )?;
    print_group(
        writer,
        report,
        "Update checksum",
        changes.update.iter().map(|entry| entry.path()),
    )?;
    print_group(
        writer,
        report,
        "Remove missing file",
        changes.remove_missing.iter().copied(),
    )?;
    print_group(
        writer,
        report,
        "Remove ignored file",
        changes.remove_ignored.iter().copied(),
    )?;
    print_group(writer, report, "Add new file", changes.add.iter().copied())?;
    writeln!(writer)?;
    ask_yes_no("Proceed with updates?")
}

/// Hashes the new files in parallel.
fn hash_new_files(algo: Algorithm, paths: &[&Path]) -> anyhow::Result<Vec<(PathBuf, Vec<u8>)>> {
    let bar = crate::progress::ProgressBar::new_with_description(Some(paths.len()), "Adding");
    let finish_bar = bar.clone();
    let owned: Vec<PathBuf> = paths.iter().map(|path| path.to_path_buf()).collect();
    let hashes = crate::parallel::for_each(owned.into_iter(), move |path| {
        let result = algo
            .hash_file(&path)
            .with_context(|| format!("Failed hashing {path:?}"));
        bar.notify_record_processed(result.as_ref().map(|r| r.size).ok());
        result.map(|r| (path, r.hash))
    })
    .collect();
    finish_bar.finish();
    hashes
}

fn apply_changes(
    catalog: &mut catalog::Catalog,
    changes: &Changes,
    writer: &mut dyn WriteColor,
) -> anyhow::Result<()> {
    let root = catalog.directory().path().to_owned();
    let relative = |path: &Path| -> anyhow::Result<String> {
        pathdiff::diff_paths(path, &root)
            .map(|relpath| relpath.to_string_lossy().into_owned())
            .ok_or_else(|| anyhow::format_err!("Unable to get relative path for {path:?}"))
    };

    let added = hash_new_files(catalog.metadata().algo(), &changes.add)?;

    for entry in &changes.update {
        let hashes = entry
            .hashes()
            .expect("verification keeps the hashes of mismatched files");
        catalog.update_entry(&relative(entry.path())?, hashes.actual.clone());
    }
    for path in changes.remove_missing.iter().chain(&changes.remove_ignored) {
        catalog.remove_entry(&relative(path)?);
    }
    for (path, hash) in added {
        catalog.update_entry(&relative(&path)?, hash);
    }

    catalog.write_signature_file(true)?;
    output::print_colored(
        writer,
        Color::Green,
        true,
        &format!(
            "Saved {}: {}.",
            catalog.metadata().signature_file_path().as_path().display(),
            changes.summary()
        ),
    )
}

/// Confirms (unless `yes`) and applies `changes`.
fn confirm_and_apply(
    changes: &Changes,
    report: &VerificationReport,
    catalog: &mut catalog::Catalog,
    yes: bool,
    nothing_message: &str,
) -> anyhow::Result<()> {
    let mut writer = output::stderr();
    if changes.is_empty() {
        output::print_colored(&mut writer, Color::Green, false, nothing_message)?;
        return Ok(());
    }
    let catalog_path = catalog
        .metadata()
        .signature_file_path()
        .as_path()
        .to_owned();
    if !yes && !confirm_changes(changes, report, &catalog_path, &mut writer)? {
        output::print_colored(&mut writer, Color::Yellow, false, "Update cancelled.")?;
        return Ok(());
    }
    apply_changes(catalog, changes, &mut writer)
}

pub(crate) fn update_catalog(params: UpdateParams) -> anyhow::Result<()> {
    if params.new_only {
        return append_catalog(AppendParams {
            yes: params.yes,
            catalog: params.catalog,
        });
    }
    if !params.yes {
        output::ensure_interactive(
            "Interactive update",
            "Use --yes to apply all changes without prompts.",
        )?;
    }

    let directory = params.catalog.discover()?;
    let verification = load_and_verify_catalog(directory, params.catalog.algo, false)?;
    let report = &verification.report;
    let mut catalog = verification.catalog;
    let mut writer = output::stderr();

    let selected: Vec<&ReportEntry> = if params.yes {
        let keep_missing = !params.prune_missing;
        let missing = report.counts().missing;
        if keep_missing && missing > 0 {
            output::warn(&format!(
                "Kept {missing} missing file(s) in the catalog. Use --prune-missing to remove them."
            ))?;
        }
        report
            .problems()
            .filter(|entry| !(keep_missing && *entry.status() == EntryStatus::Missing))
            .collect()
    } else {
        match select_interactively(report, &mut writer)? {
            Some(selected) => selected,
            None => {
                output::print_colored(&mut writer, Color::Yellow, false, "Update cancelled.")?;
                return Ok(());
            }
        }
    };

    let changes = Changes::new(selected, &verification.ignored);
    confirm_and_apply(&changes, report, &mut catalog, params.yes, "Nothing to do.")
}

pub(crate) fn append_catalog(params: AppendParams) -> anyhow::Result<()> {
    if !params.yes {
        output::ensure_interactive(
            "Interactive append",
            "Use --yes to add all new files without prompts.",
        )?;
    }

    let directory = params.catalog.discover()?;
    let verification = load_and_verify_catalog(directory, params.catalog.algo, true)?;
    let report = &verification.report;
    let mut catalog = verification.catalog;

    let new_files = report
        .entries()
        .iter()
        .filter(|entry| *entry.status() == EntryStatus::Unknown);
    let changes = Changes::new(new_files, &[]);
    confirm_and_apply(
        &changes,
        report,
        &mut catalog,
        params.yes,
        "No new files to add.",
    )
}
