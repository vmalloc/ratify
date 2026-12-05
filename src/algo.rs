use anyhow::Context;
use blake3::Hasher as Blake3;
use digest::Digest;
use md5::Md5;
use sha1::Sha1;
use sha2::Sha256;
use sha2::Sha512;
use std::path::{Path, PathBuf};
use strum::{EnumIter, EnumString, IntoEnumIterator, IntoStaticStr};

#[derive(
    Debug,
    PartialEq,
    Eq,
    IntoStaticStr,
    EnumString,
    EnumIter,
    strum::Display,
    Clone,
    Copy,
    serde::Serialize,
    serde::Deserialize,
    clap::ValueEnum,
)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Algorithm {
    Blake3,
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl Algorithm {
    pub const DEFAULT_SIGN: Self = Self::Sha256;

    /// File names a catalog of this algorithm can have in `root`, in lookup order.
    fn catalog_file_names(self, root: &Path) -> Vec<String> {
        let mut names = vec![format!("ratify-catalog.{self}"), format!("ratify.{self}")];
        if let Some(dir_name) = root.file_name() {
            names.push(format!("{}.{self}", dir_name.to_string_lossy()));
        }
        names
    }

    /// Returns every catalog file that exists in `root`, in lookup order.
    pub fn find_catalogs(root: &Path) -> Vec<(Self, PathBuf)> {
        Self::iter()
            .flat_map(|algo| {
                algo.catalog_file_names(root)
                    .into_iter()
                    .map(move |name| (algo, root.join(name)))
            })
            .filter(|(_, path)| {
                tracing::debug!("Searching for {path:?}...");
                path.is_file()
            })
            .collect()
    }

    /// Whether `path` has the name of a catalog file of any algorithm in `root`.
    pub fn is_catalog_file(root: &Path, path: &Path) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        parent == root
            && Self::iter().any(|algo| {
                algo.catalog_file_names(root)
                    .iter()
                    .any(|candidate| name == candidate.as_str())
            })
    }

    pub fn lookup_description(root: &Path) -> String {
        let dir_name = root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "<dirname>".into());
        format!("ratify-catalog.<algo>, ratify.<algo> or {dir_name}.<algo>")
    }

    pub fn try_deduce_from_file(file_path: &Path) -> Option<Self> {
        let file_name = file_path.file_name()?.to_string_lossy();
        if let Some(extension) = file_name.split('.').next_back() {
            Self::iter().find(|variant| extension.eq_ignore_ascii_case(&variant.to_string()))
        } else {
            None
        }
    }
}

macro_rules! hash_impl {
    ($self:expr, $file:expr, $($algo:tt),*) => {
        match $self {
            $(Self::$algo => {

                let mut hasher = $algo::new();
                let res = std::io::copy($file, &mut hasher)?;
                std::io::Result::Ok((res, Vec::from(hasher.finalize().as_slice())))
            }),*
        }
    };
}

/// Result of hashing a file: its size in bytes and the computed digest.
pub struct HashResult {
    pub size: u64,
    pub hash: Vec<u8>,
}

impl Algorithm {
    pub fn hash_file(&self, p: impl AsRef<Path>) -> anyhow::Result<HashResult> {
        let path = p.as_ref();
        let mut file =
            std::fs::File::open(path).with_context(|| format!("{path:?}: Failed opening file"))?;

        let (size, hash) = hash_impl!(self, &mut file, Blake3, Md5, Sha1, Sha256, Sha512)?;
        Ok(HashResult { size, hash })
    }
}
