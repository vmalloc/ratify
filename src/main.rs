use algo::Algorithm;
use anyhow::Context;
use clap::{Parser, Subcommand};
use std::{
    collections::HashSet,
    io::IsTerminal,
    path::{Path, PathBuf},
};
use strum::IntoEnumIterator;
use termcolor::Color;
use tracing_subscriber::{filter::LevelFilter, EnvFilter};
use utils::{read_key, Canonicalizeable, Key};

mod algo;
mod catalog;
mod config;
mod errors;
mod output;
mod parallel;
mod progress;
mod reporting;
mod tui;
mod update;
mod utils;

use reporting::ReportFormatter;

const EXIT_PROBLEMS: i32 = 1;
const EXIT_ERROR: i32 = 3;

const EXIT_CODES_HELP: &str = "\
Exit codes:
  0  Success. All cataloged files verified
  1  Verification found changed, missing or unknown files
  2  Invalid command line
  3  Error, for example a missing catalog or an unreadable file";

#[derive(Parser, Debug)]
struct SignParams {
    /// Hash algorithm [default: default_sign_algo in ~/.config/ratify.toml, else sha256]
    #[clap(short = 'a', long, value_enum)]
    algo: Option<Algorithm>,
    /// Catalog file to write instead of <PATH>/ratify-catalog.<ALGO>.
    /// A relative path is relative to the current directory
    #[clap(long)]
    catalog_file: Option<PathBuf>,
    /// Replace an existing catalog file without asking
    #[clap(long)]
    overwrite: bool,
    /// Directory to sign
    #[clap(default_value = ".")]
    path: PathBuf,
}

#[derive(clap::Args)]
struct CatalogArgs {
    /// Hash algorithm of the catalog [default: detected from the catalog file name]
    #[clap(short = 'a', long, value_enum)]
    algo: Option<Algorithm>,

    /// Catalog file to use instead of searching <PATH> and its parent directories.
    /// A relative path is relative to the current directory
    #[clap(long)]
    catalog_file: Option<PathBuf>,

    /// Directory to check. If it has no catalog, ratify uses the catalog of the
    /// nearest parent directory and checks only this directory
    #[clap(default_value = ".")]
    path: PathBuf,
}

impl CatalogArgs {
    fn discover(&self) -> anyhow::Result<catalog::Directory> {
        catalog::Directory::discover(&self.path, self.catalog_file.clone(), self.algo)
    }
}

#[derive(Parser)]
struct TestParams {
    /// Report format
    #[clap(long = "report", value_enum, default_value_t = ReportType::Plain)]
    report_type: ReportType,

    /// Write the report to this file instead of stdout. Fails if the file exists
    #[clap(long)]
    report_filename: Option<PathBuf>,

    /// Only check that cataloged files exist, without reading their contents
    /// (fast way to find missing or new files)
    #[clap(long)]
    existence_only: bool,

    /// Do not fail when there are files that are not in the catalog
    #[clap(long)]
    allow_unknown: bool,

    /// Browse the results in an interactive terminal UI
    #[clap(long, conflicts_with_all = ["report_type", "report_filename"])]
    tui: bool,

    #[clap(flatten)]
    catalog: CatalogArgs,
}

#[derive(Parser)]
struct UpdateParams {
    /// Apply all changes without prompting. Missing files stay in the catalog
    /// unless --prune-missing is also given
    #[clap(long)]
    yes: bool,

    /// With --yes, also remove catalog entries of missing files
    #[clap(long, requires = "yes")]
    prune_missing: bool,

    /// Only add new files. Same as `ratify append`
    #[clap(long)]
    new_only: bool,

    #[clap(flatten)]
    catalog: CatalogArgs,
}

#[derive(Parser)]
struct AppendParams {
    /// Add all new files without prompting
    #[clap(long)]
    yes: bool,

    #[clap(flatten)]
    catalog: CatalogArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Creates a new catalog for a directory, signing its contents recursively
    Sign {
        #[clap(flatten)]
        params: SignParams,
    },

    /// Verifies a directory against its catalog
    #[command(visible_alias = "verify")]
    Test {
        #[clap(flatten)]
        params: TestParams,
    },
    /// Reviews changed, missing and new files, and updates the catalog
    Update {
        #[clap(flatten)]
        params: UpdateParams,
    },
    /// Adds new files to the catalog without changing existing entries
    Append {
        #[clap(flatten)]
        params: AppendParams,
    },
    /// Lists the available hash algorithms
    ListAlgos,
}

#[derive(Parser)]
#[command(
    version = env!("CARGO_PKG_VERSION"),
    about = "Creates and verifies checksum catalogs of directory trees",
    after_help = EXIT_CODES_HELP
)]
struct Opts {
    /// Show more log output (-v: info, -vv: debug)
    #[arg(short, long = "verbose", action = clap::ArgAction::Count, global = true)]
    verbosity: u8,

    #[clap(subcommand)]
    command: Command,
}

#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq)]
enum ReportType {
    Json,
    Plain,
}

fn checksum_entry(
    algo: Algorithm,
    dir_entry: walkdir::DirEntry,
    relative_filename: String,
) -> anyhow::Result<(u64, String, Vec<u8>)> {
    let path = dir_entry.path();

    tracing::debug!("Checksumming {path:?}...");

    let result = algo
        .hash_file(path)
        .with_context(|| format!("Failed hashing {path:?}"))?;

    tracing::debug!("Checksumming {path:?} complete: {:?}", result.hash);
    Ok((result.size, relative_filename, result.hash))
}

struct Verification {
    report: reporting::VerificationReport,
    catalog: catalog::Catalog,
    /// Cataloged files that `.ratify-ignore` now excludes.
    ignored: Vec<PathBuf>,
}

/// Whether a cataloged entry should still be considered part of the catalog,
/// or has since been excluded by a `.ratify-ignore` rule.
fn should_keep_entry(
    entry_path: &Path,
    root_path: &Path,
    ignore_matcher: &ignore::gitignore::Gitignore,
) -> bool {
    match pathdiff::diff_paths(entry_path, root_path) {
        Some(relpath) => {
            let ignored = catalog::is_ignored(ignore_matcher, &relpath.to_string_lossy());
            tracing::debug!(
                "Ignore check: entry={entry_path:?} root={root_path:?} relpath={relpath:?} ignored={ignored}"
            );
            !ignored
        }
        None => {
            tracing::debug!(
                "Ignore check: entry={entry_path:?} root={root_path:?} diff_paths returned None; keeping"
            );
            true
        }
    }
}

fn print_catalog_header(catalog: &catalog::Catalog) -> anyhow::Result<()> {
    let metadata = catalog.metadata();
    let mut line = format!(
        "Catalog: {} ({})",
        metadata.signature_file_path().as_path().display(),
        metadata.algo()
    );
    if let Some(scope) = catalog.directory().scope() {
        line.push_str(&format!(", checking only {}", scope.display()));
    }
    output::print_colored(&mut output::stderr(), Color::Black, true, &line)
}

fn warn_ignored_entries(ignored: &[PathBuf], root: &Path) -> anyhow::Result<()> {
    for path in ignored {
        let relative = path.strip_prefix(root).unwrap_or(path);
        output::warn(&format!(
            "{} is in the catalog but matches a .ratify-ignore rule, so it is skipped. \
             Run `ratify update` to remove it from the catalog",
            relative.display()
        ))?;
    }
    Ok(())
}

fn load_and_verify_catalog(
    directory: catalog::Directory,
    algo_param: Option<Algorithm>,
    existence_only: bool,
) -> anyhow::Result<Verification> {
    let catalog = directory.load(algo_param)?;
    let catalog_path = catalog
        .metadata()
        .signature_file_path()
        .as_path()
        .to_owned();
    let algo = catalog.metadata().algo();
    let root_path = catalog.directory().path().to_owned();
    print_catalog_header(&catalog)?;

    let walk = catalog
        .directory()
        .walk_files(HashSet::from([catalog_path.clone()]))?;
    let all_paths_thread = std::thread::spawn(move || {
        walk.map(|file| file.and_then(|(entry, _)| entry.path().try_canonicalize()))
            .collect::<Result<HashSet<_>, _>>()
    });

    // Catalog entries that now match a .ratify-ignore rule were signed before
    // the rule was added. Skip them, so an ignored file is never verified and
    // never reported as unknown.
    let ignore_matcher = catalog.directory().load_ignore_matcher()?;
    let (entries, ignored_entries): (Vec<_>, Vec<_>) = catalog
        .iter_scoped_entries()
        .partition(|entry| should_keep_entry(entry.path(), &root_path, &ignore_matcher));
    let ignored: Vec<PathBuf> = ignored_entries
        .iter()
        .map(|entry| entry.path().to_owned())
        .collect();
    warn_ignored_entries(&ignored, &root_path)?;

    let description = if existence_only {
        "Checking"
    } else {
        "Verifying"
    };
    let bar = crate::progress::ProgressBar::new_with_description(Some(entries.len()), description);
    let finish_bar = bar.clone();

    let mut report = crate::parallel::for_each(entries.into_iter(), move |entry| {
        let res = if existence_only {
            entry.verify_existence().inspect_err(|e| {
                tracing::info!("Failed existence check for {:?}: {e:?}", entry.path())
            })
        } else {
            entry
                .verify(algo)
                .inspect_err(|e| tracing::info!("Failed checksum for {:?}: {e:?}", entry.path()))
        };
        bar.notify_record_processed(res.as_ref().map(|r| r.processed_size()).ok());
        res
    })
    .collect::<anyhow::Result<reporting::VerificationReport>>()?;
    finish_bar.finish();

    let all_paths = all_paths_thread
        .join()
        .unwrap()
        .context("Failed listing all files in directory")?;

    report.finalize(&root_path, &catalog_path, algo, all_paths);

    Ok(Verification {
        report,
        catalog,
        ignored,
    })
}

/// Asks a yes/no question. Only `y` means yes.
fn ask_yes_no(question: &str) -> anyhow::Result<bool> {
    let mut writer = output::stderr();
    output::write_colored(
        &mut writer,
        Color::Cyan,
        false,
        &format!("{question} [y/N]: "),
    )?;
    let key = read_key()?;
    let answer = key == Key::Char('y');
    eprintln!("{}", if answer { "y" } else { "n" });
    Ok(answer)
}

fn create_catalog(params: SignParams, config: &config::Config) -> anyhow::Result<()> {
    let directory = catalog::Directory::from_params(&params.path, params.catalog_file)?;

    let algo = params
        .algo
        .or(config.default_sign_algo)
        .unwrap_or(Algorithm::DEFAULT_SIGN);

    let catalog_file_path = directory.get_catalog_file_path(algo);
    let catalog_file_path = catalog_file_path.as_path();

    if catalog_file_path.exists() && !params.overwrite {
        if !output::is_interactive() {
            anyhow::bail!(
                "Catalog file {catalog_file_path:?} already exists. Use --overwrite to replace it."
            );
        }
        output::print_colored(
            &mut output::stderr(),
            Color::Yellow,
            false,
            &format!("Catalog file {catalog_file_path:?} already exists."),
        )?;
        if !ask_yes_no("Overwrite existing catalog file?")? {
            eprintln!("Kept the existing catalog.");
            return Ok(());
        }
    }

    let mut catalog = directory.empty_catalog(algo);

    let bar = crate::progress::ProgressBar::new_with_description(None, "Signing");
    let total_size = catalog.populate_with_progress(Some(bar.clone()))?;
    bar.finish();

    catalog.write_signature_file(catalog_file_path.exists())?;
    output::print_colored(
        &mut output::stderr(),
        Color::Green,
        false,
        &format!(
            "Signed {} files ({}) into {}",
            catalog.len(),
            human_bytes::human_bytes(total_size as f64),
            catalog_file_path.display()
        ),
    )
}

fn open_report_file(path: &Path) -> anyhow::Result<std::fs::File> {
    tracing::debug!("Opening report file {path:?} for writing...");
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .with_context(|| format!("Failed creating report file {path:?}"))
}

fn test_catalog(params: TestParams) -> anyhow::Result<()> {
    let start = std::time::Instant::now();
    if params.tui && !(output::is_interactive() && std::io::stdout().is_terminal()) {
        anyhow::bail!("--tui needs an interactive terminal. Run without --tui to print a report.");
    }

    let directory = params.catalog.discover()?;

    if let Some(path) = params
        .report_filename
        .as_deref()
        .filter(|path| path.exists())
    {
        anyhow::bail!("Report file {path:?} already exists");
    }

    let report =
        load_and_verify_catalog(directory, params.catalog.algo, params.existence_only)?.report;
    let elapsed = start.elapsed();

    // The report file is created only now. If it were created before the
    // walk, it could take the place of a missing cataloged file.
    let report_file = params
        .report_filename
        .as_deref()
        .map(open_report_file)
        .transpose()?;

    if params.tui {
        crate::tui::run(&report)?;
    }

    let mut report_writer: Box<dyn termcolor::WriteColor> = match report_file {
        Some(file) => Box::new(termcolor::NoColor::new(file)),
        None => Box::new(output::stdout()),
    };

    match params.report_type {
        ReportType::Json => {
            crate::reporting::JsonFormatter.format(&report, elapsed, &mut report_writer)
        }
        ReportType::Plain => crate::reporting::PlainFormatter {
            existence_only: params.existence_only,
        }
        .format(&report, elapsed, &mut report_writer),
    }?;

    report.result(params.allow_unknown)
}

fn main() {
    if let Err(e) = entry_point() {
        let code = match e.downcast_ref::<errors::Error>() {
            Some(err) => {
                eprintln!("{err}");
                EXIT_PROBLEMS
            }
            None => {
                eprintln!("ERROR: {e:#}");
                EXIT_ERROR
            }
        };
        std::process::exit(code);
    }
}

fn entry_point() -> anyhow::Result<()> {
    let opts = Opts::parse();
    let config = config::Config::load()?;

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::default().add_directive(
                match opts.verbosity {
                    0 => LevelFilter::ERROR,
                    1 => LevelFilter::INFO,
                    _ => LevelFilter::DEBUG,
                }
                .into(),
            ),
        )
        .with_writer(std::io::stderr)
        .compact()
        .init();

    match opts.command {
        Command::Sign { params } => create_catalog(params, &config),
        Command::Test { params } => test_catalog(params),
        Command::Update { params } => update::update_catalog(params),
        Command::Append { params } => update::append_catalog(params),
        Command::ListAlgos => {
            for algo in Algorithm::iter() {
                println!("{algo}");
            }
            Ok(())
        }
    }
}
