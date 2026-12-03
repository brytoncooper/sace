use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use oxc_resolver::{
    FileMetadata, FileSystem, FileSystemOs, ResolveError, ResolveOptions, ResolverGeneric,
    TsconfigDiscovery,
};

/// Resolve against the live source paths and projected configuration of one graph view.
#[derive(Default)]
pub(super) struct GraphFiles {
    root: Option<PathBuf>,
    files: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
    configs: BTreeMap<PathBuf, String>,
}

impl GraphFiles {
    pub(super) fn new(
        root: Option<PathBuf>,
        files: BTreeSet<PathBuf>,
        configs: BTreeMap<PathBuf, String>,
    ) -> Self {
        let directories = files
            .iter()
            .chain(configs.keys())
            .flat_map(|file| file.ancestors().skip(1))
            .map(Path::to_path_buf)
            .collect();
        Self {
            root,
            files,
            directories,
            configs,
        }
    }

    fn virtual_metadata(&self, path: &Path) -> Option<FileMetadata> {
        if self.files.contains(path) || self.configs.contains_key(path) {
            Some(FileMetadata::new(true, false, false))
        } else if self.directories.contains(path) {
            Some(FileMetadata::new(false, true, false))
        } else {
            None
        }
    }

    fn disk_allowed(&self, path: &Path) -> bool {
        self.root.as_ref().is_some_and(|root| {
            path.strip_prefix(root).is_ok_and(|relative| {
                !relative
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                    && (relative
                        .components()
                        .any(|part| part.as_os_str() == "node_modules")
                        || relative
                            .extension()
                            .is_some_and(|extension| extension == "json"))
            })
        })
    }
}

impl FileSystem for GraphFiles {
    fn new() -> Self {
        Self::default()
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.read_to_string(path).map(String::into_bytes)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        if let Some(source) = self.configs.get(path) {
            Ok(source.clone())
        } else if self.disk_allowed(path) {
            FileSystemOs::read_to_string(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        if let Some(metadata) = self.virtual_metadata(path) {
            Ok(metadata)
        } else if self.disk_allowed(path) {
            FileSystemOs::metadata(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        if let Some(metadata) = self.virtual_metadata(path) {
            Ok(metadata)
        } else if self.disk_allowed(path) {
            FileSystemOs::symlink_metadata(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        if self.disk_allowed(path) {
            FileSystemOs::read_link(path)
        } else {
            Err(io::Error::from(io::ErrorKind::NotFound).into())
        }
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if self.virtual_metadata(path).is_some() {
            Ok(path.to_path_buf())
        } else if self.disk_allowed(path) {
            FileSystemOs::canonicalize(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }
}

pub(super) fn module_resolver(
    files: GraphFiles,
    configured_project: Option<PathBuf>,
) -> (ResolverGeneric<GraphFiles>, ResolverGeneric<GraphFiles>) {
    let discovery = configured_project.map_or(TsconfigDiscovery::Auto, |config_file| {
        TsconfigDiscovery::Manual(oxc_resolver::TsconfigOptions {
            config_file,
            references: oxc_resolver::TsconfigReferences::Auto,
        })
    });
    let type_options = ResolveOptions {
        tsconfig: Some(discovery),
        extensions: [
            ".ts", ".tsx", ".mts", ".cts", ".d.ts", ".js", ".jsx", ".mjs", ".cjs", ".json",
        ]
        .map(str::to_owned)
        .to_vec(),
        extension_alias: [
            (".js", &[".ts", ".tsx", ".d.ts", ".js"][..]),
            (".jsx", &[".tsx", ".jsx"][..]),
            (".mjs", &[".mts", ".d.mts", ".mjs"][..]),
            (".cjs", &[".cts", ".d.cts", ".cjs"][..]),
        ]
        .into_iter()
        .map(|(extension, aliases)| {
            (
                extension.to_owned(),
                aliases.iter().map(|alias| (*alias).to_owned()).collect(),
            )
        })
        .collect(),
        condition_names: ["types", "import", "node", "default"]
            .map(str::to_owned)
            .to_vec(),
        main_fields: ["types", "typings", "module", "main"]
            .map(str::to_owned)
            .to_vec(),
        node_path: false,
        ..ResolveOptions::default()
    };

    let mut value_options = type_options.clone();
    value_options.condition_names.retain(|name| name != "types");
    value_options
        .main_fields
        .retain(|name| name != "types" && name != "typings");
    value_options
        .extensions
        .sort_by_key(|name| name.starts_with(".d."));
    for (_, aliases) in &mut value_options.extension_alias {
        // For value uses, retain JavaScript implementation edges when an adjacent declaration
        // file describes the same module.
        aliases.sort_by_key(|alias| alias.starts_with(".d."));
    }
    let values = ResolverGeneric::new_with_file_system(files, value_options);
    let types = values.clone_with_options(type_options);
    (values, types)
}
