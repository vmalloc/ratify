use anyhow::Context;
use itertools::Itertools;
use std::{
    collections::{BTreeMap, HashSet},
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    algo::Algorithm,
    checksum_entry,
    reporting::EntryStatus,
    utils::{CanonicalPath, Canonicalizeable},
};

/// Name of the optional ignore file at the root of a signed directory.
pub(crate) const IGNORE_FILE_NAME: &str = ".ratify-ignore";

/// Returns whether the given directory-relative path is excluded by the matcher.
///
/// Uses `matched_path_or_any_parents` (rather than `matched`) so directory-style
/// patterns (e.g. `/build/`) still exclude files beneath them, since directories
/// are filtered out of the walk before reaching this check.
pub(crate) fn is_ignored(matcher: &ignore::gitignore::Gitignore, relpath: &str) -> bool {
    matcher
        .matched_path_or_any_parents(Path::new(relpath), false)
        .is_ignore()
}

pub struct Directory {
    path: CanonicalPath<PathBuf>,
    catalog_path: Option<CanonicalPath<PathBuf>>,
    /// A subdirectory of `path`. When set, only files below it are checked.
    scope: Option<PathBuf>,
}

/// One file found by [`Directory::walk_files`], with its path relative to the
/// catalog root.
pub(crate) type WalkedFile = (walkdir::DirEntry, String);

/// Makes `file` absolute against the current directory. Resolves symlinks in
/// its parent directory, so it compares equal to the paths found by the walk.
/// The file itself does not need to exist.
fn resolve_file_path(file: &Path) -> anyhow::Result<CanonicalPath<PathBuf>> {
    let absolute = std::path::absolute(file)
        .with_context(|| format!("Failed resolving catalog file path {file:?}"))?;
    let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        anyhow::bail!("Invalid catalog file path {file:?}");
    };
    let parent = std::fs::canonicalize(parent)
        .with_context(|| format!("Failed resolving directory of catalog file {file:?}"))?;
    Ok(parent.join(name).assume_canonical())
}

fn canonical_dir(path: &Path) -> anyhow::Result<CanonicalPath<PathBuf>> {
    let path =
        std::fs::canonicalize(path).with_context(|| format!("Failed resolving path {path:?}"))?;
    if !path.is_dir() {
        anyhow::bail!("{path:?} is not a directory");
    }
    Ok(path.assume_canonical())
}

fn has_catalog(dir: &Path, algo: Option<Algorithm>) -> bool {
    Algorithm::find_catalogs(dir)
        .iter()
        .any(|(found, _)| algo.is_none_or(|algo| algo == *found))
}

impl Directory {
    /// Builds the directory that `sign` writes a new catalog for.
    pub fn from_params(
        path: impl AsRef<Path>,
        catalog_file: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            path: canonical_dir(path.as_ref())?,
            catalog_path: catalog_file.as_deref().map(resolve_file_path).transpose()?,
            scope: None,
        })
    }

    /// Finds the catalog for an existing directory. If `path` has no catalog,
    /// searches its parent directories, and limits the check to `path`.
    pub fn discover(
        path: impl AsRef<Path>,
        catalog_file: Option<PathBuf>,
        algo: Option<Algorithm>,
    ) -> anyhow::Result<Self> {
        let mut directory = Self::from_params(path, catalog_file)?;
        if directory.catalog_path.is_some() || has_catalog(directory.path(), algo) {
            return Ok(directory);
        }
        let root = directory
            .path()
            .ancestors()
            .skip(1)
            .find(|ancestor| has_catalog(ancestor, algo))
            .map(Path::to_owned);
        if let Some(root) = root {
            tracing::debug!("Using catalog of parent directory {root:?}");
            let scope = std::mem::replace(&mut directory.path, root.assume_canonical());
            directory.scope = Some(scope.as_path().to_owned());
        }
        Ok(directory)
    }

    /// The directory to check: the scope if one is set, else the catalog root.
    pub fn scan_path(&self) -> &Path {
        self.scope.as_deref().unwrap_or(self.path())
    }

    pub fn scope(&self) -> Option<&Path> {
        self.scope.as_deref()
    }

    fn no_catalog_error(&self, algo: Option<Algorithm>) -> anyhow::Error {
        let names = match algo {
            Some(algo) => Algorithm::lookup_description(self.path()).replace("<algo>", algo.into()),
            None => Algorithm::lookup_description(self.path()),
        };
        anyhow::format_err!(
            "No catalog found in {:?} or its parent directories (looked for {names}). \
             Run `ratify sign` to create one, or pass --catalog-file",
            self.path()
        )
    }

    fn locate_catalog(
        &self,
        algo: Option<Algorithm>,
    ) -> anyhow::Result<(Algorithm, CanonicalPath<PathBuf>)> {
        if let Some(custom_file) = &self.catalog_path {
            let algo = algo
                .or_else(|| Algorithm::try_deduce_from_file(custom_file.as_path()))
                .ok_or_else(|| anyhow::format_err!(
                    "Failed to detect algorithm from catalog file {custom_file:?}. Please specify algorithm explicitly using --algo"
                ))?;
            return Ok((algo, custom_file.clone()));
        }

        let candidates: Vec<_> = Algorithm::find_catalogs(self.path())
            .into_iter()
            .filter(|(found, _)| algo.is_none_or(|algo| algo == *found))
            .collect();
        let Some((algo, path)) = candidates.first().cloned() else {
            return Err(self.no_catalog_error(algo));
        };
        if candidates.len() > 1 {
            let names = candidates
                .iter()
                .map(|(_, path)| crate::output::file_name(path))
                .join(", ");
            crate::output::warn(&format!(
                "Several catalogs found ({names}). Using {}. Pass --algo or --catalog-file to choose.",
                crate::output::file_name(&path)
            ))?;
        }
        Ok((algo, path.assume_canonical()))
    }

    pub fn load(self, algo: Option<Algorithm>) -> anyhow::Result<Catalog> {
        let (algo, filename) = self.locate_catalog(algo)?;

        tracing::debug!("Opening signature file {filename:?}...");
        let file = std::io::BufReader::new(
            std::fs::File::open(filename.as_path())
                .with_context(|| format!("Failed opening {:?}", filename))?,
        );
        let mut entries = BTreeMap::new();

        for (lineno, line) in file.lines().enumerate().map(|(lineno, l)| (lineno + 1, l)) {
            let line = line.with_context(|| format!("Failed reading {filename:?}"))?;
            let Some((hash, entry_path)) = parse_catalog_line(&line)
                .with_context(|| format!("Line {lineno} of {filename:?}"))?
            else {
                continue;
            };

            let prev = entries.insert(entry_path.to_string(), hash);
            if prev.is_some() {
                anyhow::bail!(
                    "Entry {entry_path:?} appears multiple times in {:?}",
                    filename
                );
            }
        }
        let metadata = Arc::new(self.catalog_metadata_with_file(algo, filename));

        Ok(Catalog {
            metadata,
            directory: self,
            entries,
        })
    }

    pub fn signature_file_path(&self, algo: Algorithm) -> CanonicalPath<PathBuf> {
        self.path
            .as_path()
            .join(self.signature_filename(algo))
            .assume_canonical()
    }

    fn signature_filename(&self, algo: Algorithm) -> String {
        format!("ratify-catalog.{algo}")
    }

    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// Builds a gitignore-style matcher rooted at this directory, loading an
    /// optional `.ratify-ignore` file from the directory root. The ignore file
    /// itself is always excluded so it is never signed or reported as unknown.
    pub(crate) fn load_ignore_matcher(&self) -> anyhow::Result<Arc<ignore::gitignore::Gitignore>> {
        let mut builder = ignore::gitignore::GitignoreBuilder::new(self.path());

        builder
            .add_line(None, IGNORE_FILE_NAME)
            .context("Failed adding self-exclusion for ignore file")?;

        let ignore_file = self.path().join(IGNORE_FILE_NAME);
        if ignore_file.exists() {
            if let Some(err) = builder.add(&ignore_file) {
                return Err(err)
                    .with_context(|| format!("Failed parsing ignore file {ignore_file:?}"));
            }
        }

        let matcher = builder.build().context("Failed building ignore matcher")?;

        Ok(Arc::new(matcher))
    }

    /// Walks the files below [`Self::scan_path`]. Skips directories, catalog
    /// files, `excluded` paths and files that `.ratify-ignore` excludes.
    pub(crate) fn walk_files(
        &self,
        excluded: HashSet<PathBuf>,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<WalkedFile>> + Send + 'static> {
        let ignore_matcher = self.load_ignore_matcher()?;
        let root = self.path().to_owned();

        Ok(walkdir::WalkDir::new(self.scan_path())
            .into_iter()
            .filter_ok(|entry| !entry.file_type().is_dir() && !entry.path().is_dir())
            .map(move |maybe_entry| {
                let entry = maybe_entry.context("Failed reading directory")?;
                let relative_path = pathdiff::diff_paths(entry.path(), &root).ok_or_else(|| {
                    anyhow::format_err!("Unable to get relative path for {:?}", entry.path())
                })?;
                let skip = excluded.contains(entry.path())
                    || Algorithm::is_catalog_file(&root, entry.path())
                    || is_ignored(&ignore_matcher, &relative_path.to_string_lossy());
                Ok((!skip).then(|| (entry, relative_path.to_string_lossy().into_owned())))
            })
            .filter_map(Result::transpose))
    }

    pub fn get_catalog_file_path(&self, algo: Algorithm) -> CanonicalPath<PathBuf> {
        if let Some(custom_file) = &self.catalog_path {
            custom_file.clone()
        } else {
            self.signature_file_path(algo)
        }
    }

    pub(crate) fn catalog_metadata_with_file(
        &self,
        algo: Algorithm,
        file_path: CanonicalPath<PathBuf>,
    ) -> CatalogMetadata {
        CatalogMetadata {
            algo,
            signature_file_path: file_path,
        }
    }

    pub(crate) fn empty_catalog(self, algo: Algorithm) -> Catalog {
        let metadata =
            Arc::new(self.catalog_metadata_with_file(algo, self.get_catalog_file_path(algo)));
        Catalog {
            directory: self,
            entries: Default::default(),
            metadata,
        }
    }
}

/// Parses one catalog line. Accepts the binary form (`<hash> *<path>`) and the
/// text form (`<hash>  <path>`) of `sha256sum` and similar tools. Returns
/// `None` for blank lines and for comment lines that start with `#` or `;`.
fn parse_catalog_line(line: &str) -> anyhow::Result<Option<(Vec<u8>, &str)>> {
    let line = line.trim_end_matches('\r');
    if line.trim().is_empty() || line.starts_with('#') || line.starts_with(';') {
        return Ok(None);
    }
    let (hash, rest) = line
        .split_once(' ')
        .ok_or_else(|| anyhow::format_err!("Syntax error: expected `<hash> *<path>`"))?;
    let path = rest
        .strip_prefix('*')
        .or_else(|| rest.strip_prefix(' '))
        .filter(|path| !path.is_empty())
        .ok_or_else(|| anyhow::format_err!("Syntax error: expected `<hash> *<path>`"))?;
    let hash = hex::decode(hash).map_err(|_| anyhow::format_err!("Invalid hash {hash:?}"))?;
    // `sha256sum ./file` writes `./file`. Keys must match the relative paths
    // that ratify computes, or updates would add duplicate entries.
    let path = path.strip_prefix("./").unwrap_or(path);
    Ok(Some((hash, path)))
}

pub(crate) struct CatalogMetadata {
    algo: Algorithm,
    signature_file_path: CanonicalPath<PathBuf>,
}

impl CatalogMetadata {
    pub(crate) fn signature_file_path(&self) -> &CanonicalPath<PathBuf> {
        &self.signature_file_path
    }

    pub(crate) fn algo(&self) -> Algorithm {
        self.algo
    }
}

pub struct Catalog {
    directory: Directory,

    entries: BTreeMap<String, Vec<u8>>,
    metadata: Arc<CatalogMetadata>,
}

impl Catalog {
    /// Hashes every file that is not in the catalog yet and adds it.
    /// Returns the number of bytes hashed.
    pub fn populate_with_progress(
        &mut self,
        progress_bar: Option<crate::progress::ProgressBar>,
    ) -> anyhow::Result<u64> {
        let existing_relpaths: HashSet<String> = self.entries.keys().cloned().collect();
        let excluded = HashSet::from([self.metadata.signature_file_path.as_path().to_owned()]);

        let iterator = self
            .directory
            .walk_files(excluded)?
            .filter_ok(move |(_, relpath)| !existing_relpaths.contains(relpath));
        let metadata = self.metadata.clone();

        let results_iter = if let Some(ref bar) = progress_bar {
            let discovery_bar = bar.clone();
            let progress_bar = progress_bar.clone();
            crate::parallel::for_each_with_discovery_callback(
                iterator,
                move |res| {
                    let result = res.and_then(|(entry, relative_path)| {
                        checksum_entry(metadata.algo, entry, relative_path)
                    });
                    if let Some(ref bar) = progress_bar {
                        bar.notify_record_processed(result.as_ref().map(|(size, _, _)| *size).ok());
                    }
                    result
                },
                Some(Box::new(move || {
                    discovery_bar.notify_file_discovered();
                })),
            )
        } else {
            crate::parallel::for_each(iterator, move |res| {
                res.and_then(|(entry, relative_path)| {
                    checksum_entry(metadata.algo, entry, relative_path)
                })
            })
        };

        let results_iter = if let Some(ref bar) = progress_bar {
            let bar_clone = bar.clone();
            results_iter.with_total_callback(move |total| {
                bar_clone.set_length(total);
            })
        } else {
            results_iter
        };

        let mut total_size = 0;
        for result in results_iter {
            let (size, relative_filename, signature) = result?;
            total_size += size;
            let prev = self.entries.insert(relative_filename, signature);
            assert!(prev.is_none(), "Entry was already in catalog!")
        }

        Ok(total_size)
    }

    pub fn write_signature_file(&self, allow_existing: bool) -> anyhow::Result<()> {
        let mut open_options = std::fs::OpenOptions::new();
        if allow_existing {
            open_options.create(true).write(true).truncate(true);
        } else {
            open_options.create_new(true).write(true);
        };
        let mut sigfile = open_options
            .open(self.metadata.signature_file_path.as_path())
            .with_context(|| {
                format!(
                    "Failed opening signature file {:?} for writing",
                    self.metadata.signature_file_path.as_path()
                )
            })?;

        for (subpath, sig) in self.entries.iter() {
            let encoded = hex::encode(sig);
            writeln!(&mut sigfile, "{encoded} *{subpath}")?;
        }

        Ok(())
    }
}

pub struct Entry {
    hash: Vec<u8>,
    path: Arc<CanonicalPath<PathBuf>>,
}

impl Entry {
    pub(crate) fn verify(&self, algo: Algorithm) -> anyhow::Result<crate::reporting::ReportEntry> {
        let result = match algo
            .hash_file(self.path.as_path())
            .with_context(|| format!("Failed hashing {:?}", self.path))
        {
            Ok(x) => x,
            Err(e) => {
                if let Some(e) = e.downcast_ref::<std::io::Error>() {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        tracing::info!("{:?} is missing!", self.path);
                        return Ok(crate::reporting::ReportEntry::new(
                            self.path.clone(),
                            0,
                            EntryStatus::Missing,
                        ));
                    }
                }
                return Err(e);
            }
        };

        if result.hash == self.hash {
            return Ok(crate::reporting::ReportEntry::new(
                self.path.clone(),
                result.size,
                EntryStatus::Ok,
            ));
        }
        Ok(crate::reporting::ReportEntry::new(
            self.path.clone(),
            result.size,
            EntryStatus::VerificationError,
        )
        .with_hashes(self.hash.clone(), result.hash))
    }

    /// Checks only whether the entry's file exists on disk, without reading or
    /// hashing its contents. Yields `Ok` when a regular file is present and
    /// `Missing` otherwise (including when the path was replaced by a directory
    /// or other non-file). Metadata is resolved through symlinks, matching how
    /// the hashing path opens the file.
    pub(crate) fn verify_existence(&self) -> anyhow::Result<crate::reporting::ReportEntry> {
        let status = match std::fs::metadata(self.path.as_path()) {
            Ok(metadata) if metadata.is_file() => EntryStatus::Ok,
            Ok(_) => {
                tracing::info!("{:?} exists but is not a regular file!", self.path);
                EntryStatus::Missing
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!("{:?} is missing!", self.path);
                EntryStatus::Missing
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed checking existence of {:?}", self.path));
            }
        };

        Ok(crate::reporting::ReportEntry::new(
            self.path.clone(),
            0,
            status,
        ))
    }

    pub fn path(&self) -> &Path {
        self.path.as_path()
    }
}

impl Catalog {
    pub(crate) fn metadata(&self) -> &CatalogMetadata {
        &self.metadata
    }

    pub fn update_entry(&mut self, relative_path: &str, hash: Vec<u8>) {
        self.entries.insert(relative_path.to_string(), hash);
    }

    pub fn remove_entry(&mut self, relative_path: &str) {
        self.entries.remove(relative_path);
    }

    pub fn directory(&self) -> &Directory {
        &self.directory
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Iterates over the entries below the scope of the directory. Without a
    /// scope, yields all entries, including absolute paths outside the root.
    pub(crate) fn iter_scoped_entries(&self) -> impl Iterator<Item = Entry> + '_ {
        let scope = self.directory.scope().map(Path::to_owned);
        self.iter_entries().filter(move |entry| {
            scope
                .as_deref()
                .is_none_or(|scope| entry.path().starts_with(scope))
        })
    }

    /// Iterates over entries by reference, leaving the catalog intact so it
    /// can still be mutated and written back afterwards.
    pub(crate) fn iter_entries(&self) -> impl Iterator<Item = Entry> + '_ {
        let root_path = self.directory.path();
        self.entries.iter().map(move |(subpath, hash)| Entry {
            path: Arc::new(root_path.join(subpath).assume_canonical()),
            hash: hash.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{is_ignored, parse_catalog_line, Directory, IGNORE_FILE_NAME};
    use assert_fs::prelude::*;

    /// Builds a matcher from an ignore file written into a fresh temp directory.
    /// The ignore file is read eagerly during `load_ignore_matcher`, and
    /// matching relative paths never touches the filesystem, so the temp
    /// directory can be dropped as soon as the matcher is built.
    fn matcher_from(contents: &str) -> ignore::gitignore::Gitignore {
        let temp = assert_fs::TempDir::new().unwrap();
        temp.child(IGNORE_FILE_NAME).write_str(contents).unwrap();
        let directory = Directory::from_params(temp.path(), None).unwrap();
        let matcher = directory.load_ignore_matcher().unwrap();
        std::sync::Arc::try_unwrap(matcher).unwrap_or_else(|arc| (*arc).clone())
    }

    #[test]
    fn bare_name_matches_any_depth() {
        let matcher = matcher_from("1\n");
        assert!(is_ignored(&matcher, "1"));
        assert!(is_ignored(&matcher, "a/1"));
        assert!(!is_ignored(&matcher, "2"));
        assert!(!is_ignored(&matcher, "a/2"));
    }

    #[test]
    fn glob_matches_any_depth() {
        let matcher = matcher_from("*.txt\n");
        assert!(is_ignored(&matcher, "x.txt"));
        assert!(is_ignored(&matcher, "a/x.txt"));
        assert!(!is_ignored(&matcher, "x.log"));
        assert!(!is_ignored(&matcher, "a/x.log"));
    }

    #[test]
    fn leading_slash_anchors_to_root_and_is_not_absolute() {
        // "/a/1" is anchored to the directory root, NOT the filesystem root.
        let matcher = matcher_from("/a/1\n");
        assert!(is_ignored(&matcher, "a/1"));
        // A same-named file deeper in the tree must NOT be excluded.
        assert!(!is_ignored(&matcher, "sub/a/1"));
        // The relative path is matched as-is (relative), never as an absolute
        // "/a/1" against the real filesystem.
        assert!(!is_ignored(&matcher, "b/1"));
    }

    #[test]
    fn comments_and_blank_lines_are_ignored() {
        let matcher = matcher_from("# a comment\n\n2\n");
        assert!(is_ignored(&matcher, "2"));
        // "# a comment" must not be treated as a pattern.
        assert!(!is_ignored(&matcher, "# a comment"));
        assert!(!is_ignored(&matcher, "1"));
    }

    #[test]
    fn ignore_file_is_self_excluded_even_when_empty() {
        let matcher = matcher_from("");
        assert!(is_ignored(&matcher, IGNORE_FILE_NAME));
    }

    #[test]
    fn missing_ignore_file_excludes_nothing_but_itself() {
        let temp = assert_fs::TempDir::new().unwrap();
        let directory = Directory::from_params(temp.path(), None).unwrap();
        let matcher = directory.load_ignore_matcher().unwrap();
        assert!(is_ignored(&matcher, IGNORE_FILE_NAME));
        assert!(!is_ignored(&matcher, "a/1"));
        assert!(!is_ignored(&matcher, "c"));
    }

    #[test]
    fn parses_binary_and_text_mode_lines() {
        let (hash, path) = parse_catalog_line("abcd *a/b c").unwrap().unwrap();
        assert_eq!((hash, path), (vec![0xab, 0xcd], "a/b c"));
        let (hash, path) = parse_catalog_line("abcd  a/b c").unwrap().unwrap();
        assert_eq!((hash, path), (vec![0xab, 0xcd], "a/b c"));
    }

    #[test]
    fn strips_leading_current_directory() {
        let (_, path) = parse_catalog_line("abcd  ./a/b").unwrap().unwrap();
        assert_eq!(path, "a/b");
    }

    #[test]
    fn skips_blank_and_comment_lines() {
        for line in ["", "   ", "# comment", "; cfv comment"] {
            assert!(parse_catalog_line(line).unwrap().is_none(), "{line:?}");
        }
    }

    #[test]
    fn rejects_malformed_lines() {
        for line in ["abcd", "abcd x", "zz *a", "abcd *"] {
            assert!(parse_catalog_line(line).is_err(), "{line:?}");
        }
    }
}
