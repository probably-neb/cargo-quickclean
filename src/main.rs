use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const FILE_CHUNK_SIZE: usize = 256;

const CYAN: &str = "\x1b[36m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

const HELP: &str = "Atomically detach and remove Cargo target directories

Usage: cargo quickclean [OPTIONS] <PATHS>...

Arguments:
  <PATHS>...  Paths or quoted globs to search recursively for Cargo projects

Options:
  -H, --hidden           Search hidden directories
  -d, --dry              List and measure targets without removing them
  -i, --ignore <PATH>    Ignore a directory; can occur more than once
  -s, --no-size          Do not print removed sizes
  -h, --help             Print help
  -V, --version          Print version

Quote globs to expand them here instead of in the shell: cargo quickclean '*'
";

struct Search {
    path: PathBuf,
    states: Vec<usize>,
    verified_dir: bool,
}

struct RemovalJob {
    root: PathBuf,
    display: PathBuf,
    bytes: AtomicU64,
    errors: Mutex<Vec<String>>,
}

struct DirNode {
    job: Arc<RemovalJob>,
    path: PathBuf,
    parent: Option<Arc<DirNode>>,
    bytes: u64,
    remaining: AtomicUsize,
}

enum RemovalWork {
    Dir(Arc<DirNode>),
    Files {
        parent: Arc<DirNode>,
        entries: Vec<(PathBuf, u64)>,
    },
}

#[derive(Clone)]
struct RemovalStatus {
    path: PathBuf,
    bytes: u64,
}

struct WorkState {
    search: VecDeque<Search>,
    removals: VecDeque<Arc<RemovalJob>>,
    removal_work: VecDeque<RemovalWork>,
    seen_search: HashSet<(PathBuf, Vec<usize>)>,
    seen_targets: HashSet<PathBuf>,
    active_search: usize,
    active_removals: Vec<Arc<RemovalJob>>,
    removed: Vec<RemovalStatus>,
    errors: Vec<String>,
    total: usize,
    complete: usize,
    failed: bool,
}

struct Shared {
    // Component sequences end with an empty component; index 0 means discovery.
    patterns: Vec<Vec<u8>>,
    dedup_search: bool,
    state: Mutex<WorkState>,
    wake: Condvar,
    done_lock: Mutex<usize>,
    done_wake: Condvar,
    next_stage: AtomicUsize,
    process_id: u32,
}

fn main() {
    let mut values = env::args_os().skip(1).collect::<Vec<_>>();
    if values.first().is_some_and(|value| value == "quickclean") {
        values.remove(0);
    }

    let mut hidden = false;
    let mut dry = false;
    let mut no_size = false;
    let mut ignores = Vec::new();
    let mut paths = Vec::new();
    let mut options = true;
    let mut index = 0;
    while index < values.len() {
        let value = &values[index];
        if options && value == "--" {
            options = false;
            index += 1;
            continue;
        }
        if !options {
            paths.push(PathBuf::from(value));
            index += 1;
            continue;
        }

        match value.to_str() {
            Some("-h" | "--help") => {
                print!("{HELP}");
                return;
            }
            Some("-V" | "--version") => {
                println!("cargo-quickclean {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            Some("-H" | "--hidden") => hidden = true,
            Some("-d" | "--dry") => dry = true,
            Some("-s" | "--no-size") => no_size = true,
            Some("-i" | "--ignore") => {
                index += 1;
                let Some(path) = values.get(index) else {
                    eprintln!("cargo quickclean: {value:?} requires a path");
                    process::exit(1);
                };
                ignores.push(PathBuf::from(path));
            }
            Some(text) if text.starts_with("--ignore=") => {
                ignores.push(PathBuf::from(&text[9..]));
            }
            Some(text) if text.starts_with('-') => {
                if text.len() > 2
                    && text[1..]
                        .chars()
                        .all(|flag| matches!(flag, 'H' | 'd' | 's'))
                {
                    for flag in text[1..].chars() {
                        match flag {
                            'H' => hidden = true,
                            'd' => dry = true,
                            's' => no_size = true,
                            _ => unreachable!(),
                        }
                    }
                } else {
                    eprintln!("cargo quickclean: unknown option {text}\n\n{HELP}");
                    process::exit(1);
                }
            }
            _ => paths.push(PathBuf::from(value)),
        }
        index += 1;
    }

    if paths.is_empty() {
        eprintln!("cargo quickclean: a path or glob is required\n\n{HELP}");
        process::exit(1);
    }

    let current_directory = match env::current_dir() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("cargo quickclean: cannot get the current directory: {error}");
            process::exit(1);
        }
    };
    let ignores = ignores
        .into_iter()
        .map(|path| absolute_path(path, &current_directory))
        .collect::<Vec<_>>();
    let mut patterns = vec![Vec::new()];
    let mut seen_patterns = HashMap::<Vec<Vec<u8>>, usize>::new();
    let mut roots = HashMap::<PathBuf, Vec<usize>>::new();
    for path in paths {
        let path = absolute_path(path, &current_directory);
        let mut root = PathBuf::new();
        let mut pattern = Vec::new();
        for component in path.components() {
            let value = component.as_os_str();
            let bytes = value.as_encoded_bytes();
            if pattern.is_empty()
                && !bytes.iter().any(|byte| matches!(byte, b'*' | b'?' | b'{' | b'}'))
            {
                root.push(value);
                continue;
            }
            if !pattern.is_empty() {
                pattern.push(b'/');
            }
            pattern.extend_from_slice(bytes);
        }
        if !root.exists() {
            eprintln!("cargo quickclean: {} does not exist", path.display());
            process::exit(1);
        }
        let mut pending = vec![pattern];
        while let Some(pattern) = pending.pop() {
            let Some(open) = pattern.iter().rposition(|byte| *byte == b'{') else {
                if pattern.contains(&b'}') {
                    eprintln!("cargo quickclean: invalid braces in {}", path.display());
                    process::exit(1);
                }
                let mut components = pattern
                    .split(|byte| *byte == b'/')
                    .filter(|component| !component.is_empty() && *component != b".")
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>();
                while components.last().is_some_and(|component| component == b"**") {
                    components.pop();
                }
                components.dedup_by(|a, b| a.as_slice() == b"**" && b.as_slice() == b"**");
                let states = roots.entry(root.clone()).or_default();
                if components.is_empty() {
                    states.clear();
                    states.push(0);
                } else if states.first() != Some(&0) {
                    let start = *seen_patterns.entry(components).or_insert_with_key(|components| {
                        let start = patterns.len();
                        patterns.extend(components.iter().cloned());
                        patterns.push(Vec::new());
                        start
                    });
                    states.push(start);
                }
                continue;
            };
            let close = pattern[open..]
                .iter()
                .position(|byte| *byte == b'}')
                .map(|i| open + i);
            let Some(close) = close.filter(|&close| pattern[open + 1..close].contains(&b',')) else {
                eprintln!("cargo quickclean: invalid braces in {}", path.display());
                process::exit(1);
            };
            for option in pattern[open + 1..close].split(|byte| *byte == b',') {
                let mut alternative = pattern[..open].to_vec();
                alternative.extend_from_slice(option);
                alternative.extend_from_slice(&pattern[close + 1..]);
                pending.push(alternative);
            }
        }
    }
    let search = roots
        .into_iter()
        .map(|(path, mut states)| {
            states.sort_unstable();
            states.dedup();
            Search {
                path,
                states,
                verified_dir: false,
            }
        })
        .collect::<VecDeque<_>>();
    let dedup_search = !(search.len() == 1 && search[0].states == [0]);
    let seen_search = if dedup_search {
        search
            .iter()
            .map(|item| (item.path.clone(), item.states.clone()))
            .collect()
    } else {
        HashSet::new()
    };

    let lane_count = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    let shared = Shared {
        patterns,
        dedup_search,
        state: Mutex::new(WorkState {
            search,
            removals: VecDeque::new(),
            removal_work: VecDeque::new(),
            seen_search,
            seen_targets: HashSet::new(),
            active_search: 0,
            active_removals: Vec::new(),
            removed: Vec::new(),
            errors: Vec::new(),
            total: 0,
            complete: 0,
            failed: false,
        }),
        wake: Condvar::new(),
        done_lock: Mutex::new(lane_count),
        done_wake: Condvar::new(),
        next_stage: AtomicUsize::new(0),
        process_id: process::id(),
    };
    let live = io::stdout().is_terminal();
    let terminal_width = env::var("COLUMNS")
        .ok()
        .and_then(|columns| columns.parse::<usize>().ok())
        .filter(|columns| *columns >= 40)
        .map(|columns| columns - 1)
        .unwrap_or(79);
    thread::scope(|scope| {
        let lanes = (0..lane_count)
            .map(|_| {
                scope.spawn(|| {
                    run(&shared, hidden, dry, no_size, live, &ignores);
                    let mut remaining = shared.done_lock.lock().unwrap();
                    *remaining -= 1;
                    if *remaining == 0 {
                        shared.done_wake.notify_all();
                    }
                })
            })
            .collect::<Vec<_>>();
        if live {
            let mut rendered_lines = 0;
            loop {
                let finished = *shared.done_lock.lock().unwrap() == 0;
                let (found, deleting, removed, errors, total, complete) = {
                    let mut state = shared.state.lock().unwrap();
                    (
                        state
                            .removals
                            .iter()
                            .map(|removal| removal.display.clone())
                            .collect::<Vec<_>>(),
                        state
                            .active_removals
                            .iter()
                            .map(|job| RemovalStatus {
                                path: job.display.clone(),
                                bytes: job.bytes.load(Ordering::Relaxed),
                            })
                            .collect::<Vec<_>>(),
                        state.removed.clone(),
                        std::mem::take(&mut state.errors),
                        state.total,
                        state.complete,
                    )
                };

                let mut lines = Vec::new();
                if !found.is_empty() {
                    lines.push(format!("{CYAN}Found:{RESET}"));
                    for path in &found {
                        lines.push(format_status(path, None, terminal_width));
                    }
                }
                if !removed.is_empty() {
                    lines.push(format!("{GREEN}Removed:{RESET}"));
                    for removal in &removed {
                        let size = (!no_size).then(|| format_size(removal.bytes));
                        lines.push(format_status(&removal.path, size, terminal_width));
                    }
                }
                if !deleting.is_empty() {
                    lines.push(format!("{YELLOW}Deleting:{RESET}"));
                    for removal in &deleting {
                        let size = (!no_size).then(|| format!("-{}", format_size(removal.bytes)));
                        lines.push(format_status(&removal.path, size, terminal_width));
                    }
                }
                let bytes = removed
                    .iter()
                    .chain(&deleting)
                    .fold(0_u64, |total, removal| total.saturating_add(removal.bytes));
                let action = if dry { "Measured" } else { "Deleted" };
                let summary = if no_size {
                    format!("{action} {complete}/{total} dirs")
                } else {
                    format!("{action} {complete}/{total} dirs -{}", format_size(bytes))
                };
                lines.push(format!("{BOLD}{summary}{RESET}"));

                let mut output = io::stdout().lock();
                if rendered_lines != 0 {
                    let _ = write!(output, "\x1b[{rendered_lines}A");
                    for _ in 0..rendered_lines {
                        let _ = write!(output, "\r\x1b[2K\n");
                    }
                    let _ = write!(output, "\x1b[{rendered_lines}A");
                    let _ = output.flush();
                }
                for error in errors {
                    eprintln!("cargo quickclean: {error}");
                }
                for line in &lines {
                    let _ = writeln!(output, "\r\x1b[2K{line}");
                }
                let _ = output.flush();
                rendered_lines = lines.len();

                if finished {
                    break;
                }
                let remaining = shared.done_lock.lock().unwrap();
                let _ = shared
                    .done_wake
                    .wait_timeout_while(remaining, Duration::from_millis(100), |count| *count != 0)
                    .unwrap();
            }
        }
        for lane in lanes {
            lane.join().expect("cleanup lane panicked");
        }
    });

    let state = shared.state.into_inner().unwrap();
    let bytes = state
        .removed
        .iter()
        .fold(0_u64, |total, removal| total.saturating_add(removal.bytes));
    let complete = state.complete;
    if !live {
        if state.total == 0 {
            println!("No target directories found.");
        } else {
            let count = if complete == state.total {
                format!("{} directories", state.total)
            } else {
                format!("{complete} of {} directories", state.total)
            };
            let action = if dry { "would remove" } else { "removed" };
            if no_size {
                println!("{action} {count}");
            } else {
                println!("{action} -{} from {count}", format_size(bytes));
            }
        }
    }

    if state.failed || complete != state.total {
        process::exit(1);
    }
}

fn run(shared: &Shared, hidden: bool, dry: bool, no_size: bool, live: bool, ignores: &[PathBuf]) {
    loop {
        let mut state = shared.state.lock().unwrap();
        while state.removal_work.is_empty()
            && state.removals.is_empty()
            && state.search.is_empty()
            && (state.active_search != 0 || !state.active_removals.is_empty())
        {
            state = shared.wake.wait(state).unwrap();
        }
        if let Some(work) = state.removal_work.pop_front() {
            drop(state);
            match work {
                RemovalWork::Dir(node) => process_removal_dir(node, shared, dry, no_size, live),
                RemovalWork::Files { parent, entries } => {
                    remove_files(&parent.job, entries);
                    finish_dir_ref(parent, shared, dry, no_size, live);
                }
            }
            continue;
        }
        if let Some(job) = state.removals.pop_front() {
            state.active_removals.push(Arc::clone(&job));
            drop(state);
            start_removal_job(job, shared, dry, no_size, live);
            continue;
        }
        let Some(Search {
            path,
            states,
            verified_dir,
        }) = state.search.pop_front()
        else {
            break;
        };
        state.active_search += 1;
        drop(state);

        let mut children = Vec::new();
        let mut errors = Vec::new();
        let mut target = None;
        let discovery = states == [0];

        'search: {
            if ignores.iter().any(|ignore| path.starts_with(ignore)) {
                break 'search;
            }
            if !verified_dir {
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        errors.push(format!("cannot inspect {}: {error}", path.display()));
                        break 'search;
                    }
                };
                if metadata.file_type().is_symlink() {
                    break 'search;
                }
                if metadata.is_file() {
                    if discovery && path.file_name() == Some(OsStr::new("Cargo.toml")) {
                        let candidate = path.parent().unwrap_or(Path::new(".")).join("target");
                        if fs::symlink_metadata(&candidate).is_ok_and(|metadata| {
                            metadata.is_dir() || metadata.file_type().is_symlink()
                        }) {
                            target = Some((candidate, false));
                        }
                    }
                    break 'search;
                }
                if !metadata.is_dir() {
                    break 'search;
                }
            }
            if discovery {
                let stale = is_stale(&path);
                let is_target = stale
                    || (path.file_name() == Some(OsStr::new("target"))
                        && path
                            .parent()
                            .is_some_and(|parent| parent.join("Cargo.toml").is_file()));
                if is_target {
                    target = Some((path.clone(), stale));
                    break 'search;
                }
            } else if states.iter().all(|&state| {
                let pattern = &shared.patterns[state];
                is_literal_pattern(pattern) && bytes_to_os_str(pattern).is_some()
            }) {
                let mut grouped: Vec<(&[u8], Vec<usize>)> = Vec::new();
                for &state in &states {
                    let literal = shared.patterns[state].as_slice();
                    if let Some((_, group)) = grouped.iter_mut().find(|(key, _)| *key == literal) {
                        group.push(state);
                    } else {
                        grouped.push((literal, vec![state]));
                    }
                }
                for (literal, group) in grouped {
                    let entry_path = path.join(bytes_to_os_str(literal).unwrap());
                    if ignores.iter().any(|ignore| entry_path.starts_with(ignore)) {
                        continue;
                    }
                    match fs::symlink_metadata(&entry_path) {
                        Ok(metadata) if metadata.is_dir() => {
                            let mut child_states = Vec::new();
                            for state in group {
                                if shared.patterns[state + 1].is_empty() {
                                    child_states.clear();
                                    child_states.push(0);
                                    break;
                                }
                                child_states.push(state + 1);
                            }
                            child_states.sort_unstable();
                            child_states.dedup();
                            children.push(Search {
                                path: entry_path,
                                states: child_states,
                                verified_dir: true,
                            });
                        }
                        Ok(_) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            ) => {}
                        Err(error) => {
                            errors.push(format!(
                                "cannot inspect {}: {error}",
                                entry_path.display()
                            ));
                        }
                    }
                }
                break 'search;
            }

            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) => {
                    errors.push(format!("cannot read {}: {error}", path.display()));
                    break 'search;
                }
            };
            let check_project =
                discovery || states.iter().any(|&state| shared.patterns[state] == b"**");
            let mut is_project = false;
            let mut target_entry: Option<(PathBuf, bool)> = None;
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        errors.push(format!(
                            "cannot read an entry in {}: {error}",
                            path.display()
                        ));
                        continue;
                    }
                };
                let file_type = match entry.file_type() {
                    Ok(file_type) => file_type,
                    Err(error) => {
                        errors.push(format!(
                            "cannot inspect {}: {error}",
                            entry.path().display()
                        ));
                        continue;
                    }
                };
                let name = entry.file_name();
                let name_bytes = name.as_encoded_bytes();
                if check_project
                    && name_bytes == b"Cargo.toml"
                    && (file_type.is_file() || (file_type.is_symlink() && entry.path().is_file()))
                {
                    is_project = true;
                    continue;
                }
                if check_project && name_bytes == b"target" {
                    if file_type.is_dir() || (discovery && file_type.is_symlink()) {
                        target_entry = Some((entry.path(), file_type.is_dir()));
                    }
                    continue;
                }
                if !file_type.is_dir() {
                    continue;
                }
                let child_states =
                    next_child_states(shared, &states, name_bytes, discovery, hidden, false);
                if child_states.is_empty() {
                    continue;
                }
                let entry_path = entry.path();
                if ignores.iter().any(|ignore| entry_path.starts_with(ignore)) {
                    continue;
                }
                children.push(Search {
                    path: entry_path,
                    states: child_states,
                    verified_dir: true,
                });
            }
            if let Some((target_path, is_dir)) = target_entry {
                if is_project && discovery {
                    target = Some((target_path, false));
                } else if is_dir {
                    let child_states = next_child_states(
                        shared,
                        &states,
                        b"target",
                        discovery,
                        hidden,
                        is_project,
                    );
                    if !child_states.is_empty()
                        && !ignores.iter().any(|ignore| target_path.starts_with(ignore))
                    {
                        children.push(Search {
                            path: target_path,
                            states: child_states,
                            verified_dir: true,
                        });
                    }
                }
            }
        }

        'target: {
            let Some((target, stale)) = target else {
                break 'target;
            };
            if ignores.iter().any(|ignore| target.starts_with(ignore)) {
                break 'target;
            }
            {
                let mut state = shared.state.lock().unwrap();
                if !state.seen_targets.insert(target.clone()) {
                    break 'target;
                }
                state.total += 1;
            }

            if !live {
                println!(
                    "found{}: {}",
                    if stale { " stale" } else { "" },
                    target.display()
                );
            }
            let path = 'detach: {
                if stale || dry {
                    break 'detach target.clone();
                }
                let metadata = match fs::symlink_metadata(&target) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        errors.push(format!("cannot inspect {}: {error}", target.display()));
                        break 'target;
                    }
                };
                if metadata.is_dir() {
                    let ignore = target.join(".gitignore");
                    if let Err(error) = fs::write(&ignore, "*\n") {
                        if matches!(
                            error.kind(),
                            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                        ) {
                            break 'detach target.clone();
                        }
                        errors.push(format!("cannot write {}: {error}", ignore.display()));
                        break 'target;
                    }
                }

                let parent = target.parent().unwrap();
                let stage = shared.next_stage.fetch_add(1, Ordering::Relaxed);
                let mut attempt = 0;
                let moved = loop {
                    let path = parent.join(format!(
                        ".cargo-quickclean-{}-{stage}-{attempt}",
                        shared.process_id
                    ));
                    match fs::symlink_metadata(&path) {
                        Ok(_) => attempt += 1,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => break path,
                        Err(error) => {
                            errors.push(format!("cannot inspect {}: {error}", path.display()));
                            break 'target;
                        }
                    }
                };
                shared
                    .state
                    .lock()
                    .unwrap()
                    .seen_targets
                    .insert(moved.clone());
                if let Err(error) = fs::rename(&target, &moved) {
                    if matches!(
                        error.kind(),
                        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                    ) {
                        break 'detach target.clone();
                    }
                    errors.push(format!("cannot move {}: {error}", target.display()));
                    break 'target;
                }
                moved
            };

            let mut state = shared.state.lock().unwrap();
            state.removals.push_back(Arc::new(RemovalJob {
                root: path,
                display: target,
                bytes: AtomicU64::new(0),
                errors: Mutex::new(Vec::new()),
            }));
            drop(state);
            shared.wake.notify_one();
        }

        let failed = !errors.is_empty();
        let mut state = shared.state.lock().unwrap();
        if live {
            state.errors.extend(errors);
        } else {
            for error in errors {
                eprintln!("cargo quickclean: {error}");
            }
        }
        state.failed |= failed;
        if shared.dedup_search {
            for child in children {
                if state
                    .seen_search
                    .insert((child.path.clone(), child.states.clone()))
                {
                    state.search.push_back(child);
                }
            }
        } else {
            state.search.extend(children);
        }
        state.active_search -= 1;
        drop(state);
        shared.wake.notify_all();
    }
}

fn start_removal_job(
    job: Arc<RemovalJob>,
    shared: &Shared,
    dry: bool,
    no_size: bool,
    live: bool,
) {
    let metadata = match fs::symlink_metadata(&job.root) {
        Ok(metadata) => metadata,
        Err(error) => {
            job.errors
                .lock()
                .unwrap()
                .push(format!("cannot inspect {}: {error}", job.root.display()));
            finish_job(&job, shared, dry, no_size, live);
            return;
        }
    };
    if !metadata.is_dir() {
        let result = if dry {
            Ok(())
        } else {
            fs::remove_file(&job.root)
        };
        match result {
            Ok(()) => {
                if !no_size {
                    job.bytes
                        .fetch_add(allocated_size(&metadata), Ordering::Relaxed);
                }
            }
            Err(error) => {
                job.errors
                    .lock()
                    .unwrap()
                    .push(format!("cannot remove {}: {error}", job.root.display()));
            }
        }
        finish_job(&job, shared, dry, no_size, live);
        return;
    }
    let root_node = Arc::new(DirNode {
        job: Arc::clone(&job),
        path: job.root.clone(),
        parent: None,
        bytes: if no_size {
            0
        } else {
            allocated_size(&metadata)
        },
        remaining: AtomicUsize::new(1),
    });
    process_removal_dir(root_node, shared, dry, no_size, live);
}

fn process_removal_dir(
    mut node: Arc<DirNode>,
    shared: &Shared,
    dry: bool,
    no_size: bool,
    live: bool,
) {
    loop {
        let entries = match fs::read_dir(&node.path) {
            Ok(entries) => entries,
            Err(error) => {
                node.job
                    .errors
                    .lock()
                    .unwrap()
                    .push(format!("cannot read {}: {error}", node.path.display()));
                match node.parent.clone() {
                    Some(parent) => finish_dir_ref(parent, shared, dry, no_size, live),
                    None => finish_job(&node.job, shared, dry, no_size, live),
                }
                return;
            }
        };

        let mut subdirs = Vec::new();
        let mut files = Vec::new();
        let mut local_bytes = 0_u64;
        let mut local_errors = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    local_errors.push(format!(
                        "cannot read an entry in {}: {error}",
                        node.path.display()
                    ));
                    continue;
                }
            };
            if no_size {
                let file_type = match entry.file_type() {
                    Ok(file_type) => file_type,
                    Err(error) => {
                        local_errors.push(format!(
                            "cannot inspect {}: {error}",
                            entry.path().display()
                        ));
                        continue;
                    }
                };
                if file_type.is_dir() {
                    subdirs.push(Arc::new(DirNode {
                        job: Arc::clone(&node.job),
                        path: entry.path(),
                        parent: Some(Arc::clone(&node)),
                        bytes: 0,
                        remaining: AtomicUsize::new(1),
                    }));
                } else if !dry {
                    files.push((entry.path(), 0));
                }
            } else {
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        local_errors.push(format!(
                            "cannot inspect {}: {error}",
                            entry.path().display()
                        ));
                        continue;
                    }
                };
                let entry_bytes = allocated_size(&metadata);
                if metadata.is_dir() {
                    subdirs.push(Arc::new(DirNode {
                        job: Arc::clone(&node.job),
                        path: entry.path(),
                        parent: Some(Arc::clone(&node)),
                        bytes: entry_bytes,
                        remaining: AtomicUsize::new(1),
                    }));
                } else if dry {
                    local_bytes = local_bytes.saturating_add(entry_bytes);
                } else {
                    files.push((entry.path(), entry_bytes));
                }
            }
        }
        if local_bytes != 0 {
            node.job.bytes.fetch_add(local_bytes, Ordering::Relaxed);
        }
        if !local_errors.is_empty() {
            node.job.errors.lock().unwrap().extend(local_errors);
        }

        let local_subdir = subdirs.pop();
        let mut remote_work = Vec::new();
        for subdir in subdirs {
            remote_work.push(RemovalWork::Dir(subdir));
        }
        let local_files = if files.len() > FILE_CHUNK_SIZE {
            let mut rest = files.split_off(FILE_CHUNK_SIZE);
            while !rest.is_empty() {
                let take = rest.len().min(FILE_CHUNK_SIZE);
                let chunk = rest.split_off(rest.len() - take);
                remote_work.push(RemovalWork::Files {
                    parent: Arc::clone(&node),
                    entries: chunk,
                });
            }
            files
        } else {
            files
        };

        let extra = remote_work.len() + usize::from(local_subdir.is_some());
        if extra != 0 {
            node.remaining.fetch_add(extra, Ordering::Relaxed);
        }
        if !remote_work.is_empty() {
            let count = remote_work.len();
            let mut state = shared.state.lock().unwrap();
            state.removal_work.extend(remote_work);
            drop(state);
            if count == 1 {
                shared.wake.notify_one();
            } else {
                shared.wake.notify_all();
            }
        }

        if !local_files.is_empty() {
            remove_files(&node.job, local_files);
        }
        finish_dir_ref(node, shared, dry, no_size, live);

        match local_subdir {
            Some(next) => node = next,
            None => return,
        }
    }
}

fn remove_files(job: &RemovalJob, entries: Vec<(PathBuf, u64)>) {
    let mut bytes = 0_u64;
    let mut errors = Vec::new();
    for (path, entry_bytes) in entries {
        match fs::remove_file(&path) {
            Ok(()) => bytes = bytes.saturating_add(entry_bytes),
            Err(error) => {
                errors.push(format!("cannot remove {}: {error}", path.display()));
            }
        }
    }
    if bytes != 0 {
        job.bytes.fetch_add(bytes, Ordering::Relaxed);
    }
    if !errors.is_empty() {
        job.errors.lock().unwrap().extend(errors);
    }
}

fn finish_dir_ref(
    mut node: Arc<DirNode>,
    shared: &Shared,
    dry: bool,
    no_size: bool,
    live: bool,
) {
    loop {
        if node.remaining.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let result = if dry {
            Ok(())
        } else {
            fs::remove_dir(&node.path)
        };
        match result {
            Ok(()) => {
                if node.bytes != 0 {
                    node.job.bytes.fetch_add(node.bytes, Ordering::Relaxed);
                }
            }
            Err(error) => {
                node.job
                    .errors
                    .lock()
                    .unwrap()
                    .push(format!("cannot remove {}: {error}", node.path.display()));
            }
        }
        match node.parent.clone() {
            Some(parent) => node = parent,
            None => {
                finish_job(&node.job, shared, dry, no_size, live);
                return;
            }
        }
    }
}

fn finish_job(job: &Arc<RemovalJob>, shared: &Shared, dry: bool, no_size: bool, live: bool) {
    let bytes = job.bytes.load(Ordering::Relaxed);
    let errors = std::mem::take(&mut *job.errors.lock().unwrap());
    let failed = !errors.is_empty();
    let action = if !failed {
        if dry { "would clean" } else { "cleaned" }
    } else {
        "partially cleaned"
    };
    if !live {
        if no_size {
            println!("{action}: {}", job.display.display());
        } else {
            println!("{action} -{}: {}", format_size(bytes), job.display.display());
        }
    }

    let mut state = shared.state.lock().unwrap();
    if live {
        state.errors.extend(errors);
    } else {
        for error in errors {
            eprintln!("cargo quickclean: {error}");
        }
    }
    state.failed |= failed;
    state.complete += usize::from(!failed);
    let active = state
        .active_removals
        .iter()
        .position(|active| Arc::ptr_eq(active, job))
        .unwrap();
    state.active_removals.remove(active);
    state.removed.push(RemovalStatus {
        path: job.display.clone(),
        bytes,
    });
    drop(state);
    shared.wake.notify_all();
}

fn next_child_states(
    shared: &Shared,
    states: &[usize],
    name: &[u8],
    discovery: bool,
    hidden: bool,
    is_project: bool,
) -> Vec<usize> {
    let hidden_name = !hidden && name.starts_with(b".");
    let stale = name.starts_with(b".cargo-quickclean-");
    if discovery {
        if hidden_name && !stale {
            return Vec::new();
        }
        return vec![0];
    }
    let mut child_states = Vec::new();
    for &state in states {
        let recursive = shared.patterns[state] == b"**";
        let next = state + usize::from(recursive);
        let value = &shared.patterns[next];
        if recursive && !hidden_name && !stale && (!is_project || name != b"target") {
            child_states.push(state);
        }
        if hidden_name && !value.starts_with(b".") {
            continue;
        }
        if !value.is_empty() && !matches_name(value, name) {
            continue;
        }
        if value.is_empty() || shared.patterns[next + 1].is_empty() {
            // Discovery subsumes every other match in this subtree.
            child_states.clear();
            child_states.push(0);
            break;
        }
        child_states.push(next + 1);
    }
    child_states.sort_unstable();
    child_states.dedup();
    child_states
}

fn is_literal_pattern(pattern: &[u8]) -> bool {
    !pattern.is_empty()
        && pattern != b".."
        && !pattern.iter().any(|byte| matches!(byte, b'*' | b'?'))
}

#[cfg(unix)]
fn bytes_to_os_str(bytes: &[u8]) -> Option<&OsStr> {
    use std::os::unix::ffi::OsStrExt;
    Some(OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn bytes_to_os_str(bytes: &[u8]) -> Option<&OsStr> {
    std::str::from_utf8(bytes).ok().map(OsStr::new)
}

fn absolute_path(path: PathBuf, current_directory: &Path) -> PathBuf {
    if let Ok(relative) = path.strip_prefix("~") {
        let Some(home) = env::var_os("HOME") else {
            eprintln!("cargo quickclean: cannot expand ~: HOME is not set");
            process::exit(1);
        };
        return PathBuf::from(home).join(relative);
    }
    if path.is_absolute() {
        path
    } else {
        current_directory.join(path)
    }
}

fn matches_name(pattern: &[u8], name: &[u8]) -> bool {
    let (mut pattern_index, mut name_index) = (0, 0);
    let mut star = None;
    while name_index < name.len() {
        if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star = Some((pattern_index, name_index));
            pattern_index += 1;
        } else if pattern_index < pattern.len()
            && (pattern[pattern_index] == b'?' || pattern[pattern_index] == name[name_index])
        {
            pattern_index += 1;
            name_index += 1;
        } else if let Some((retry_pattern, retry_name)) = star {
            star = Some((retry_pattern, retry_name + 1));
            pattern_index = retry_pattern + 1;
            name_index = retry_name + 1;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

fn is_stale(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b".cargo-quickclean-"))
}

#[cfg(unix)]
fn allocated_size(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.blocks().saturating_mul(512)
}

#[cfg(not(unix))]
fn allocated_size(metadata: &fs::Metadata) -> u64 {
    metadata.len()
}

fn format_status(path: &Path, size: Option<String>, width: usize) -> String {
    let size_width = size.as_ref().map_or(0, |size| size.chars().count() + 2);
    let path_width = width.saturating_sub(size_width).max(1);
    let path = path.display().to_string();
    let length = path.chars().count();
    let path = if length > path_width {
        let suffix = path
            .chars()
            .skip(length - path_width.saturating_sub(1))
            .collect::<String>();
        format!("…{suffix}")
    } else {
        path
    };
    match size {
        Some(size) => format!("{DIM}{path:<path_width$}{RESET}  {size}"),
        None => format!("{DIM}{path}{RESET}"),
    }
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}
