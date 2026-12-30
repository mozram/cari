mod btrfs;
mod cli;
mod config;
mod index;
mod linux;
mod mounts;
mod protocol;
mod query_socket;
mod ram_index;
mod signals;
mod watcher;

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use index::{matches_query, FileIndex};
use linux::{O_DIRECTORY, O_RDONLY};
use query_socket::QueryServer;
use ram_index::{RamIndex, SharedRamIndex};

struct MountedRoot {
    path: PathBuf,
    mount: std::fs::File,
    tree_id: u64,
}

fn main() {
    if let Err(error) = run() {
        if error.kind() == io::ErrorKind::Interrupted && signals::requested() {
            return;
        }
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    match cli::parse_args(std::env::args_os())? {
        cli::Command::Help(program) => {
            println!("{}", cli::usage(&program));
            Ok(())
        }
        cli::Command::Version => {
            println!("cari {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        cli::Command::ListBtrfsMounts => {
            for mount_point in mounts::list_btrfs_mounts()? {
                println!("{}", mount_point.display());
            }
            Ok(())
        }
        cli::Command::Search(arguments) => run_search(arguments),
        cli::Command::Watch(arguments) => run_watch(arguments),
    }
}

fn run_search(arguments: cli::SearchOptions) -> io::Result<()> {
    signals::install()?;
    let total_start = Instant::now();
    let search_root = std::fs::canonicalize(&arguments.search_root)?;
    if !std::fs::metadata(&search_root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "search root must be a directory",
        ));
    }

    let discovered_mounts = mounts::list_btrfs_mounts()?;
    let candidates = mounts::mounts_covering_or_below(&search_root, &discovered_mounts);
    let valid_mounts: Vec<MountedRoot> = open_valid_mounts(&candidates, arguments.verbose)
        .into_iter()
        .filter(|mount| {
            mount.path.starts_with(&search_root) || search_root.starts_with(&mount.path)
        })
        .collect();
    if valid_mounts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no valid Btrfs mount point covering or below {}",
                search_root.display()
            ),
        ));
    }

    if arguments.verbose {
        eprintln!("Search root: {}", search_root.display());
        eprintln!("Using Btrfs mount point(s):");
        for mount in &valid_mounts {
            eprintln!("  {}", mount.path.display());
        }
    }

    let mut total_entries = 0_usize;
    let mut printed_paths = HashSet::new();
    let mut matches = 0_usize;
    let mut printed_default_paths = 0_usize;
    for mount in valid_mounts {
        let discovery_start = Instant::now();
        if arguments.verbose {
            eprintln!("Discovering subvolumes for {}", mount.path.display());
        }
        let (root_refs, subvolumes) = btrfs::discover_subvolumes(
            mount.mount.as_raw_fd(),
            mount.tree_id,
            &mount.path,
            arguments.include_snapshots,
        )?;
        if arguments.verbose {
            eprintln!(
                "  subvolume discovery for {}: {:.3} s ({} subvolumes; {} root references)",
                mount.path.display(),
                discovery_start.elapsed().as_secs_f64(),
                subvolumes.len(),
                root_refs.len()
            );
        }

        let scan_start = Instant::now();
        if arguments.verbose {
            eprintln!("Scanning Btrfs metadata for {}", mount.path.display());
        }
        let entries = btrfs::scan_entries(mount.mount.as_raw_fd(), &subvolumes)?;
        if arguments.verbose {
            eprintln!(
                "  metadata scan for {}: {:.3} s ({} entries)",
                mount.path.display(),
                scan_start.elapsed().as_secs_f64(),
                entries.len()
            );
        }
        total_entries = total_entries.saturating_add(entries.len());

        let index_start = Instant::now();
        if arguments.verbose {
            eprintln!("Reconstructing paths for {}", mount.path.display());
        }
        let index = FileIndex::build(entries, &subvolumes)?;
        if arguments.verbose {
            eprintln!(
                "  path reconstruction for {}: {:.3} s",
                mount.path.display(),
                index_start.elapsed().as_secs_f64()
            );
        }

        for path in index
            .entries
            .iter()
            .filter_map(|entry| entry.path.as_deref())
        {
            if !path.starts_with(&search_root) {
                continue;
            }
            if !matches_query(path, arguments.search.as_deref()) {
                continue;
            }
            if arguments.search.is_some() {
                if printed_paths.insert(path.to_path_buf()) {
                    matches += 1;
                    println!("{}", path.display());
                }
            } else if printed_default_paths < 25 && printed_paths.insert(path.to_path_buf()) {
                printed_default_paths += 1;
                println!("{}", path.display());
            }
        }
    }

    if arguments.verbose {
        if arguments.search.is_some() {
            eprintln!("matching entries: {matches}");
        }
        eprintln!(
            "total indexing time: {:.3} s; total indexed entries: {}",
            total_start.elapsed().as_secs_f64(),
            total_entries
        );
    }

    Ok(())
}

fn open_valid_mounts(paths: &[PathBuf], verbose: bool) -> Vec<MountedRoot> {
    let mut mounts = Vec::new();
    let mut seen = HashSet::new();
    for candidate in paths {
        let path = match std::fs::canonicalize(candidate) {
            Ok(path) => path,
            Err(error) => {
                if verbose {
                    eprintln!(
                        "Skipping unavailable Btrfs mount {}: {error}",
                        candidate.display()
                    );
                }
                continue;
            }
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        let mount = match OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_RDONLY)
            .open(&path)
        {
            Ok(mount) => mount,
            Err(error) => {
                if verbose {
                    eprintln!(
                        "Skipping unavailable Btrfs mount {}: {error}",
                        path.display()
                    );
                }
                continue;
            }
        };
        match mount.metadata() {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                if verbose {
                    eprintln!("Skipping non-directory Btrfs mount {}", path.display());
                }
                continue;
            }
            Err(error) => {
                if verbose {
                    eprintln!(
                        "Skipping unreadable Btrfs mount {}: {error}",
                        path.display()
                    );
                }
                continue;
            }
        }
        let tree_id = match btrfs::mounted_tree_id(mount.as_raw_fd()) {
            Ok(tree_id) => tree_id,
            Err(error) => {
                if verbose {
                    eprintln!("Skipping invalid Btrfs mount {}: {error}", path.display());
                }
                continue;
            }
        };
        mounts.push(MountedRoot {
            path,
            mount,
            tree_id,
        });
    }
    mounts
}

fn run_watch(arguments: cli::WatchOptions) -> io::Result<()> {
    signals::install()?;
    let config = arguments
        .config_file
        .as_deref()
        .map(config::load)
        .transpose()?
        .unwrap_or_default();
    let search_root_argument = arguments.search_root.or(config.watch_root).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "watch requires a root path or a watch_root in --config",
        )
    })?;
    let search_root = std::fs::canonicalize(&search_root_argument)?;
    if !std::fs::metadata(&search_root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "watch root must be a directory",
        ));
    }
    let ignored_paths = config::resolve_ignore_paths(&search_root, &config.ignore_paths)?;

    let all_paths = mounts::list_btrfs_mounts()?;
    let all_mounts = open_valid_mounts(&all_paths, arguments.verbose);
    let all_mount_paths: Vec<PathBuf> = all_mounts.iter().map(|mount| mount.path.clone()).collect();
    let selected_mount_paths: HashSet<PathBuf> =
        mounts::mounts_covering_or_below(&search_root, &all_mount_paths)
            .into_iter()
            .collect();
    let selected_mounts: Vec<&MountedRoot> = all_mounts
        .iter()
        .filter(|mount| selected_mount_paths.contains(&mount.path))
        .collect();
    if selected_mounts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no valid Btrfs mount point covering or below {}",
                search_root.display()
            ),
        ));
    }

    let mut anchors = Vec::with_capacity(all_mounts.len());
    for mount in &all_mounts {
        match btrfs::filesystem_id(mount.mount.as_raw_fd()) {
            Ok(fsid) => anchors.push(watcher::Anchor {
                fsid,
                tree_id: mount.tree_id,
                path: mount.path.clone(),
                fd: mount.mount.as_raw_fd(),
            }),
            Err(error) if selected_mount_paths.contains(&mount.path) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "cannot identify Btrfs filesystem for {}: {error}",
                        mount.path.display()
                    ),
                ));
            }
            Err(error) => {
                if arguments.verbose {
                    eprintln!(
                        "Skipping Btrfs watch anchor {}: {error}",
                        mount.path.display()
                    );
                }
            }
        }
    }
    let selected_anchors: Vec<watcher::Anchor> = anchors
        .iter()
        .filter(|anchor| selected_mount_paths.contains(&anchor.path))
        .cloned()
        .collect();
    if selected_anchors.len() != selected_mounts.len() {
        return Err(io::Error::other(
            "could not identify every selected Btrfs filesystem",
        ));
    }

    let mut watch_session =
        watcher::WatchSession::initialize(&anchors, &selected_anchors, arguments.verbose)?;
    let mut ram_index = RamIndex::new(search_root.clone());
    populate_ram_index(
        &mut ram_index,
        &search_root,
        &selected_mounts,
        &selected_anchors,
        arguments.include_snapshots,
        &ignored_paths,
        Some(&mut watch_session),
        arguments.verbose,
    )?;
    ram_index.retain_search_root(&ignored_paths)?;
    ram_index.discard_directory_flags();
    let shared_index = Arc::new(SharedRamIndex::new(ram_index)?);
    let query_server = QueryServer::start(Arc::clone(&shared_index))?;
    if arguments.verbose {
        eprintln!("KRunner query socket: {}", query_server.path().display());
    }

    let selected_paths: Vec<PathBuf> = selected_mounts
        .iter()
        .map(|mount| mount.path.clone())
        .collect();
    protocol::emit_watch_ready(
        &search_root,
        &selected_paths,
        &watch_session.anchor_paths(),
        watch_session.rename_events_supported(),
        &ignored_paths,
    )?;

    let pending = match watch_session.drain_pending(&search_root, &ignored_paths) {
        Ok(events) => events,
        Err(error) => return report_watch_error(error),
    };
    process_changes(
        pending,
        &shared_index,
        &search_root,
        &selected_mounts,
        &selected_anchors,
        arguments.include_snapshots,
        &ignored_paths,
        arguments.verbose,
    )?;

    while !signals::requested() {
        match watch_session.wait_for_changes(&search_root, &ignored_paths) {
            Ok(events) => process_changes(
                events,
                &shared_index,
                &search_root,
                &selected_mounts,
                &selected_anchors,
                arguments.include_snapshots,
                &ignored_paths,
                arguments.verbose,
            )?,
            Err(error) => return report_watch_error(error),
        }
    }
    Ok(())
}

fn path_is_scoped_to_mount(
    path: &std::path::Path,
    current_mount: &std::path::Path,
    mount_paths: &[PathBuf],
) -> bool {
    path.starts_with(current_mount)
        && !mount_paths.iter().any(|nested_mount| {
            nested_mount != current_mount
                && nested_mount.starts_with(current_mount)
                && path.starts_with(nested_mount)
        })
}

#[allow(clippy::too_many_arguments)]
fn populate_ram_index(
    index: &mut RamIndex,
    search_root: &std::path::Path,
    selected_mounts: &[&MountedRoot],
    selected_anchors: &[watcher::Anchor],
    include_snapshots: bool,
    ignored_paths: &config::IgnoreRules,
    mut watch_session: Option<&mut watcher::WatchSession>,
    verbose: bool,
) -> io::Result<()> {
    let mut next_cache_tree_id = 1_u64;
    let mount_paths: Vec<PathBuf> = selected_mounts
        .iter()
        .map(|mount| mount.path.clone())
        .collect();
    for mount in selected_mounts {
        let fsid = selected_anchors
            .iter()
            .find(|anchor| anchor.path == mount.path)
            .map(|anchor| anchor.fsid)
            .ok_or_else(|| io::Error::other("missing filesystem identity for selected mount"))?;
        let needs_directory_marks = watch_session
            .as_deref()
            .is_some_and(|session| session.requires_directory_marks(&fsid, &mount.path));
        if verbose {
            eprintln!("Indexing Btrfs mount metadata for {}", mount.path.display());
        }
        let (_, subvolumes) = btrfs::discover_subvolumes(
            mount.mount.as_raw_fd(),
            mount.tree_id,
            &mount.path,
            include_snapshots,
        )?;
        let relevant_subvolumes: Vec<btrfs::Subvolume> = subvolumes
            .into_iter()
            .filter(|subvolume| {
                subvolume.prefix.starts_with(search_root)
                    || search_root.starts_with(&subvolume.prefix)
            })
            .collect();
        let mut cache_tree_ids = HashMap::with_capacity(relevant_subvolumes.len());
        let mut tree_ids = Vec::with_capacity(relevant_subvolumes.len());
        for subvolume in &relevant_subvolumes {
            let cache_tree_id = next_cache_tree_id;
            next_cache_tree_id = next_cache_tree_id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("RAM cache subvolume ID space exhausted"))?;
            cache_tree_ids.insert(subvolume.tree_id, cache_tree_id);
            tree_ids.push(cache_tree_id);
            index.add_subvolume(cache_tree_id, &subvolume.prefix)?;
        }
        btrfs::scan_entries_into(
            mount.mount.as_raw_fd(),
            &relevant_subvolumes,
            &cache_tree_ids,
            needs_directory_marks,
            index,
        )?;

        if needs_directory_marks {
            let directories = index
                .directory_paths_for_trees(&tree_ids)?
                .into_iter()
                .filter(|path| path_is_scoped_to_mount(path, &mount.path, &mount_paths))
                .filter(|path| !ignored_paths.is_ignored(path))
                .collect::<Vec<_>>();
            let marked = watch_session
                .as_deref_mut()
                .ok_or_else(|| io::Error::other("missing watch session during mark prepass"))?
                .add_directory_marks(&fsid, &mount.path, &directories)?;
            if verbose {
                eprintln!(
                    "directory-mark prepass for {}: marked {marked} directories",
                    mount.path.display()
                );
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_changes(
    changes: Vec<watcher::Change>,
    shared_index: &Arc<SharedRamIndex>,
    search_root: &std::path::Path,
    selected_mounts: &[&MountedRoot],
    selected_anchors: &[watcher::Anchor],
    include_snapshots: bool,
    ignored_paths: &config::IgnoreRules,
    verbose: bool,
) -> io::Result<()> {
    for change in changes {
        let rebuild_reason = {
            let mut index = shared_index.write()?;
            match &change {
                watcher::Change::Created(path) => index
                    .upsert_path(path)?
                    .then(|| format!("created path has an unresolved parent: {}", path.display())),
                watcher::Change::Deleted(path) => {
                    index.delete_path(path)?;
                    None
                }
                watcher::Change::Renamed(old_path, new_path) => {
                    index.rename_path(old_path, new_path)?.then(|| {
                        format!(
                            "rename could not be applied: {} -> {}",
                            old_path.display(),
                            new_path.display()
                        )
                    })
                }
                watcher::Change::ResyncRequired(path, reason) => Some(format!(
                    "watcher requested resync ({reason}) at {}",
                    path.display()
                )),
            }
        };
        if let Some(reason) = rebuild_reason {
            if verbose {
                eprintln!(
                    "Refreshing RAM path cache for {}: {reason}",
                    search_root.display()
                );
            }
            let mut refreshed = RamIndex::new(search_root.to_path_buf());
            populate_ram_index(
                &mut refreshed,
                search_root,
                selected_mounts,
                selected_anchors,
                include_snapshots,
                ignored_paths,
                None,
                verbose,
            )?;
            refreshed.retain_search_root(ignored_paths)?;
            refreshed.discard_directory_flags();
            *shared_index.write()? = refreshed;
        }
        emit_change(change)?;
    }
    Ok(())
}

fn emit_change(change: watcher::Change) -> io::Result<()> {
    match change {
        watcher::Change::Created(path) => protocol::emit_created(&path),
        watcher::Change::Deleted(path) => protocol::emit_deleted(&path),
        watcher::Change::Renamed(old_path, new_path) => {
            protocol::emit_renamed(&old_path, &new_path)
        }
        watcher::Change::ResyncRequired(path, reason) => {
            protocol::emit_resync_required(&path, reason)
        }
    }
}

fn report_watch_error(error: watcher::WatchError) -> io::Result<()> {
    let (code, message) = match &error {
        watcher::WatchError::QueueOverflow => (
            "queue_overflow",
            String::from("fanotify queue overflow; rebuild the watched index"),
        ),
        watcher::WatchError::Io(error) => ("watch_failed", error.to_string()),
    };
    protocol::emit_error(code, &message, true)?;
    Err(io::Error::other(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_mark_prepass_keeps_paths_in_their_mount_scope() {
        let mount_paths = vec![
            PathBuf::from("/"),
            PathBuf::from("/home"),
            PathBuf::from("/mnt/d"),
        ];
        assert!(!path_is_scoped_to_mount(
            std::path::Path::new("/home"),
            std::path::Path::new("/"),
            &mount_paths
        ));
        assert!(!path_is_scoped_to_mount(
            std::path::Path::new("/mnt/d/project"),
            std::path::Path::new("/"),
            &mount_paths
        ));
        assert!(!path_is_scoped_to_mount(
            std::path::Path::new("/home/user"),
            std::path::Path::new("/mnt/d"),
            &mount_paths
        ));
        assert!(path_is_scoped_to_mount(
            std::path::Path::new("/home"),
            std::path::Path::new("/home"),
            &mount_paths
        ));
        assert!(path_is_scoped_to_mount(
            std::path::Path::new("/home/user"),
            std::path::Path::new("/home"),
            &mount_paths
        ));
        assert!(path_is_scoped_to_mount(
            std::path::Path::new("/home-old"),
            std::path::Path::new("/"),
            &mount_paths
        ));
        assert!(!path_is_scoped_to_mount(
            std::path::Path::new("/home/user"),
            std::path::Path::new("/"),
            &mount_paths
        ));
        assert!(!path_is_scoped_to_mount(
            std::path::Path::new("/home-old"),
            std::path::Path::new("/home"),
            &mount_paths
        ));
    }
}
