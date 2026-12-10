// Console subsystem on purpose: Atlas spawns `--console` with CREATE_NO_WINDOW,
// and a windowless GUI-subsystem child keeps Windows' app-starting cursor
// spinning for ~5 s after every launch.

mod folder_sizes;

#[cfg(not(windows))]
pub mod arena_index;

#[cfg(not(windows))]
pub mod linux_daemon;

#[cfg(not(windows))]
fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let args: Vec<String> = std::env::args().collect();
    let foreground = args.iter().any(|a| a == "--console" || a == "-c");
    linux_daemon::run_daemon(foreground)
}

#[cfg(windows)]
mod mapped_index;

#[cfg(windows)]
mod windows_impl {
    use super::folder_sizes;
    use super::mapped_index;

    use anyhow::Context as _;
    use atlas_core::search::service::{
        ServiceRequest, ServiceResponse, PIPE_PATH, PROTOCOL_VERSION,
    };
    use atlas_core::search::volume_index::{ChangeRecord, FileRecord, VolumeIndex};
    use atlas_core::search::{
        SearchBackendStatus, SearchBatch, SearchCategory, SearchOrigin, SearchProgress,
        SearchQuery, SearchResult, SearchScope,
    };
    use atlas_win_space::ntfs::{self, CheckpointError};
    use mapped_index::MappedVolume;
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, HashSet, VecDeque};
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io::{self, BufWriter, Write as _};
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, RwLock};
    use std::thread;
    use std::time::{Duration, Instant};
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::{define_windows_service, service_control_handler, service_dispatcher};
    use windows_sys::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{RevertToSelf, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        FlushFileBuffers, GetLogicalDrives, MoveFileExW, ReadFile, WriteFile,
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, ImpersonateNamedPipeClient,
        PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
    };

    const SERVICE_NAME: &str = "AtlasSearchService";

    struct VolumeFolderSizes {
        ledger: folder_sizes::VolumeSizeLedger,
        journal_id: u64,
        next_usn: i64,
        /// Volume serial of the volume the ledger was built for. File IDs are
        /// only meaningful together with their volume identity, so queries
        /// compare the opened directory's volume serial against this before
        /// trusting a record-number hit (mount points make the drive letter
        /// of the path an unreliable selector).
        volume_serial: u32,
        /// Files whose size could not be read yet; they are retried on later
        /// passes until a successful update or a confirmed deletion.
        pending_size_refs: std::collections::HashMap<u64, u64>,
    }

    struct State {
        volumes: RwLock<Vec<(char, MappedVolume)>>,
        folder_sizes: RwLock<std::collections::HashMap<char, VolumeFolderSizes>>,
        progress: RwLock<Vec<SearchProgress>>,
        latest_query: AtomicU64,
        search_gate: Mutex<()>,
        search_cache: Mutex<IncrementalSearchCache>,
    }

    #[derive(Default)]
    struct IncrementalSearchCache {
        text: String,
        scope: SearchScope,
        filters: atlas_core::search::SearchFilters,
        matches: Vec<(char, u64)>,
    }

    impl Default for State {
        fn default() -> Self {
            Self {
                volumes: RwLock::new(Vec::new()),
                folder_sizes: RwLock::new(std::collections::HashMap::new()),
                progress: RwLock::new(Vec::new()),
                latest_query: AtomicU64::new(0),
                search_gate: Mutex::new(()),
                search_cache: Mutex::new(IncrementalSearchCache::default()),
            }
        }
    }

    pub fn main() -> anyhow::Result<()> {
        let arguments: Vec<String> = std::env::args().collect();
        if let Some(position) = arguments.iter().position(|argument| argument == "--probe") {
            let query = arguments
                .get(position + 1)
                .context("--probe requires a query")?;
            let state = State::default();
            let directory = data_directory();
            for letter in drive_letters() {
                let path = index_path(&directory, letter);
                if let Ok(volume) = MappedVolume::open(&path) {
                    state
                        .volumes
                        .write()
                        .unwrap_or_else(|error| error.into_inner())
                        .push((letter, volume));
                }
            }
            let sequence = arguments.iter().any(|argument| argument == "--sequence");
            let queries: Vec<String> = if sequence {
                query
                    .char_indices()
                    .map(|(offset, character)| query[..offset + character.len_utf8()].to_owned())
                    .collect()
            } else {
                vec![query.clone()]
            };
            for (index, text) in queries.iter().enumerate() {
                let generation = index as u64 + 1;
                let mut request = SearchQuery::text(text);
                request.generation = generation;
                request.limit = 25;
                request.interactive =
                    sequence || arguments.iter().any(|argument| argument == "--interactive");
                let batch = execute_search(&state, &request);
                if index + 1 == queries.len() {
                    for result in batch.results {
                        println!("{}", result.path.display());
                    }
                }
            }
            if arguments.iter().any(|argument| argument == "--hold") {
                eprintln!("probe holding for 30 seconds (pid {})", std::process::id());
                thread::sleep(Duration::from_secs(30));
            }
            return Ok(());
        }
        if arguments.iter().any(|arg| arg == "--install") {
            return install_service();
        }
        if arguments.iter().any(|arg| arg == "--uninstall") {
            return uninstall_service();
        }
        if arguments.iter().any(|arg| arg == "--console") {
            return run(Arc::new(AtomicBool::new(false)));
        }
        service_dispatcher::start(SERVICE_NAME, ffi_service_main)
            .context("start service dispatcher")?;
        Ok(())
    }

    fn install_service() -> anyhow::Result<()> {
        use std::os::windows::process::CommandExt;
        use windows_service::service::ServiceAccess;
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

        let current_exe = std::env::current_exe()?;
        let path_str = current_exe.to_string_lossy();
        let bin_path_arg = format!("\"{path_str}\"");

        let already_exists =
            ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
                .and_then(|manager| manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS))
                .ok();

        if let Some(service) = already_exists {
            let _ = std::process::Command::new("sc.exe")
                .args(["stop", SERVICE_NAME])
                .creation_flags(0x0800_0000)
                .status();
            let deadline = Instant::now() + Duration::from_secs(15);
            while service
                .query_status()
                .is_ok_and(|s| s.current_state != ServiceState::Stopped)
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(50));
            }
            drop(service);
            let status = std::process::Command::new("sc.exe")
                .args([
                    "config",
                    SERVICE_NAME,
                    "binPath=",
                    &bin_path_arg,
                    "start=",
                    "auto",
                    "DisplayName=",
                    "Atlas Search Service",
                ])
                .creation_flags(0x0800_0000)
                .status()?;
            if !status.success() {
                anyhow::bail!("sc.exe config failed with status {status}");
            }
            eprintln!("Service '{SERVICE_NAME}' updated with start=auto.");
        } else {
            let status = std::process::Command::new("sc.exe")
                .args([
                    "create",
                    SERVICE_NAME,
                    "binPath=",
                    &bin_path_arg,
                    "start=",
                    "auto",
                    "DisplayName=",
                    "Atlas Search Service",
                ])
                .creation_flags(0x0800_0000)
                .status()?;
            if !status.success() {
                anyhow::bail!("sc.exe create failed with status {status}");
            }
            eprintln!("Service '{SERVICE_NAME}' registered with start=auto.");
        }

        let start_status = std::process::Command::new("sc.exe")
            .args(["start", SERVICE_NAME])
            .creation_flags(0x0800_0000)
            .status()?;
        if start_status.success() {
            eprintln!("Service '{SERVICE_NAME}' started successfully.");
        } else {
            eprintln!("Service '{SERVICE_NAME}' registered; start returned {start_status}");
        }
        Ok(())
    }

    fn uninstall_service() -> anyhow::Result<()> {
        use std::os::windows::process::CommandExt;
        use windows_service::service::ServiceAccess;
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
        let service = match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS) {
            Ok(service) => service,
            Err(windows_service::Error::Winapi(error))
                if error.raw_os_error()
                    == Some(
                        windows_sys::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST as i32,
                    ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let _ = std::process::Command::new("sc.exe")
            .args(["stop", SERVICE_NAME])
            .creation_flags(0x0800_0000)
            .status();
        let deadline = Instant::now() + Duration::from_secs(30);
        while service.query_status()?.current_state != ServiceState::Stopped {
            anyhow::ensure!(
                Instant::now() < deadline,
                "Search service did not stop; refusing to remove a running installation"
            );
            thread::sleep(Duration::from_millis(50));
        }
        drop(service); // Do not keep the registration marked for deletion.
        let status = std::process::Command::new("sc.exe")
            .args(["delete", SERVICE_NAME])
            .creation_flags(0x0800_0000)
            .status()?;
        if !status.success() {
            anyhow::bail!("sc.exe delete failed with status {status}");
        }
        eprintln!("Service '{SERVICE_NAME}' uninstalled successfully.");
        Ok(())
    }

    define_windows_service!(ffi_service_main, service_main);

    fn stop_pipe_server(stop: &AtomicBool, pipe_path: &str) {
        stop.store(true, Ordering::Release);
        // ConnectNamedPipe blocks between clients. Wake that accept so the main
        // loop can observe Stop and report Stopped to the service manager.
        // Retry off the SCM callback thread to cover Stop racing pipe creation.
        let pipe_path = pipe_path.to_owned();
        thread::spawn(move || {
            for _ in 0..100 {
                if fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&pipe_path)
                    .is_ok()
                {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
    }

    fn service_main(_arguments: Vec<OsString>) {
        let stop = Arc::new(AtomicBool::new(false));
        let handler_stop = stop.clone();
        let Ok(handle) = service_control_handler::register(SERVICE_NAME, move |control| {
            match control {
        ServiceControl::Stop | ServiceControl::Shutdown => { stop_pipe_server(&handler_stop, PIPE_PATH); windows_service::service_control_handler::ServiceControlHandlerResult::NoError }
        ServiceControl::Interrogate => windows_service::service_control_handler::ServiceControlHandlerResult::NoError,
        _ => windows_service::service_control_handler::ServiceControlHandlerResult::NotImplemented,
    }
        }) else {
            return;
        };
        let _ = handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::ZERO,
            process_id: None,
        });
        let _ = run(stop);
        let _ = handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::ZERO,
            process_id: None,
        });
    }

    fn run(stop: Arc<AtomicBool>) -> anyhow::Result<()> {
        use windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS;
        use windows_sys::Win32::System::Threading::CreateMutexW;

        let mutex_name: Vec<u16> = OsStr::new(r"Global\AtlasSearchServiceSingleInstance")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mutex = unsafe { CreateMutexW(null_mut(), 1, mutex_name.as_ptr()) };
        if unsafe { windows_sys::Win32::Foundation::GetLastError() } == ERROR_ALREADY_EXISTS {
            eprintln!("Atlas Search Service is already running.");
            return Ok(());
        }

        eprintln!("Atlas Search Service {}", env!("CARGO_PKG_VERSION"));
        eprintln!("Index directory: {}", data_directory().display());
        let state = Arc::new(State::default());
        let worker_state = state.clone();
        let worker_stop = stop.clone();
        thread::spawn(move || index_loop(&worker_state, &worker_stop));
        let sizes_state = state.clone();
        let sizes_stop = stop.clone();
        thread::spawn(move || folder_sizes_loop(&sizes_state, &sizes_stop));
        let result = serve_pipe(state, &stop);
        if !mutex.is_null() && mutex != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(mutex) };
        }
        result
    }

    fn index_loop(state: &State, stop: &AtomicBool) {
        let data_dir = data_directory();
        let _ = fs::create_dir_all(&data_dir);
        let mut last_walk_refresh = Instant::now();
        for letter in drive_letters() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            set_progress(state, letter, SearchBackendStatus::Loading, 0);
            match load_or_build(letter, &data_dir, stop) {
                Ok(index) => {
                    let count = index.len() as u64;
                    state
                        .volumes
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((letter, index));
                    set_progress(state, letter, SearchBackendStatus::Ready, count);
                }
                Err(error) => set_progress(
                    state,
                    letter,
                    SearchBackendStatus::Error(error.to_string()),
                    0,
                ),
            }
        }
        const WALK_REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);
        while !stop.load(Ordering::Acquire) {
            let mut needs_mft_rebuild = Vec::new();
            let mut needs_walk_refresh = Vec::new();
            let refresh_due = last_walk_refresh.elapsed() >= WALK_REFRESH_INTERVAL;
            {
                let mut volumes = state.volumes.write().unwrap_or_else(|e| e.into_inner());
                for (letter, index) in volumes.iter_mut() {
                    match replay_mapped(*letter, index) {
                        Err(
                            CheckpointError::JournalChanged | CheckpointError::JournalTruncated,
                        ) => {
                            needs_mft_rebuild.push(*letter);
                        }
                        Err(CheckpointError::Io(error)) => {
                            if index.journal_id == 0 && refresh_due {
                                needs_walk_refresh.push(*letter);
                            } else if index.len() == 0 {
                                set_progress(
                                    state,
                                    *letter,
                                    SearchBackendStatus::Error(error.to_string()),
                                    0,
                                );
                            }
                        }
                        Ok(()) => {}
                    }
                }
            }
            for letter in needs_mft_rebuild {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                set_progress(state, letter, SearchBackendStatus::Loading, 0);
                // Drop the active mmap before MoveFileExW replaces the index file on Windows.
                {
                    let mut volumes = state.volumes.write().unwrap_or_else(|e| e.into_inner());
                    volumes.retain(|(existing, _)| *existing != letter);
                }
                let path = index_path(&data_dir, letter);
                match rebuild(letter, &path).and_then(|rebuilt| {
                    drop(rebuilt);
                    MappedVolume::open(&path)
                }) {
                    Ok(rebuilt) => {
                        let count = rebuilt.len() as u64;
                        state
                            .volumes
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((letter, rebuilt));
                        set_progress(state, letter, SearchBackendStatus::Ready, count);
                    }
                    Err(rebuild_error) => set_progress(
                        state,
                        letter,
                        SearchBackendStatus::Error(rebuild_error.to_string()),
                        0,
                    ),
                }
            }
            if !needs_walk_refresh.is_empty() {
                last_walk_refresh = Instant::now();
                for letter in needs_walk_refresh {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    let Some(built) = build_walk_volume_index(letter, stop) else {
                        return;
                    };
                    // Drop the active mmap only right before atomic save + reopen.
                    let previous = {
                        let mut volumes = state.volumes.write().unwrap_or_else(|e| e.into_inner());
                        volumes
                            .iter()
                            .position(|(existing, _)| *existing == letter)
                            .map(|pos| volumes.remove(pos))
                    };
                    drop(previous);
                    match save_and_open_crawl(letter, &data_dir, built) {
                        Ok(rebuilt) => {
                            let count = rebuilt.len() as u64;
                            state
                                .volumes
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .push((letter, rebuilt));
                            set_progress(state, letter, SearchBackendStatus::Ready, count);
                        }
                        Err(error) => set_progress(
                            state,
                            letter,
                            SearchBackendStatus::Error(error.to_string()),
                            0,
                        ),
                    }
                }
            }
            thread::sleep(Duration::from_secs(2));
        }
    }

    fn folder_sizes_loop(state: &State, stop: &AtomicBool) {
        let mut tracked_letters = Vec::new();
        // Letters whose ledger is not installed (invalidated checkpoint or a
        // failed initial catch-up); keep retrying them while rebuilding.
        let mut retry_letters: Vec<char> = Vec::new();
        for letter in drive_letters() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            match build_volume_folder_sizes(letter, stop) {
                Ok(Some(entry)) => {
                    eprintln!(
                        "[{letter}:\\] folder-size ledger ready: {} dirs, {} files",
                        entry.ledger.dir_count(),
                        entry.ledger.file_count()
                    );
                    state
                        .folder_sizes
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(letter, entry);
                    tracked_letters.push(letter);
                }
                Ok(None) => {
                    // build_volume_folder_sizes returns None for unsupported
                    // volumes and for a failed initial journal catch-up; retry
                    // the latter on the maintenance loop.
                    let root = PathBuf::from(format!("{letter}:\\"));
                    if atlas_win_space::mft_space::supported(&root) {
                        retry_letters.push(letter);
                    }
                }
                Err(err) if is_permission_denied(&err) => {
                    // Unelevated console mode cannot stream raw $MFT; exit quietly so
                    // Atlas uses its background directory-size fallback with zero spin.
                    return;
                }
                Err(err) => {
                    eprintln!("[{letter}:\\] folder-size ledger skipped: {err}");
                }
            }
        }

        if tracked_letters.is_empty() && retry_letters.is_empty() {
            return;
        }

        while !stop.load(Ordering::Acquire) {
            let mut rebuild_letters = Vec::new();
            {
                let mut map = state
                    .folder_sizes
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                for (&letter, entry) in map.iter_mut() {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    match replay_folder_sizes(letter, entry) {
                        Ok(()) => {}
                        Err(
                            CheckpointError::JournalChanged | CheckpointError::JournalTruncated,
                        ) => {
                            rebuild_letters.push(letter);
                        }
                        Err(CheckpointError::Io(_)) => {}
                    }
                }
                // An invalidated ledger must not keep answering queries (its
                // numeric hits would suppress the directory-walk fallback);
                // queries miss until a rebuild is installed.
                for letter in &rebuild_letters {
                    map.remove(letter);
                }
            }
            // Retry invalidated letters and any letter still without an active
            // ledger, even when no ledger is currently installed for it.
            let mut to_try: Vec<char> = Vec::new();
            for letter in rebuild_letters.iter().chain(retry_letters.iter()) {
                if !to_try.contains(letter) {
                    to_try.push(*letter);
                }
            }
            for letter in to_try {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                match build_volume_folder_sizes(letter, stop) {
                    Ok(Some(rebuilt)) => {
                        state
                            .folder_sizes
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(letter, rebuilt);
                        retry_letters.retain(|candidate| *candidate != letter);
                    }
                    _ => {
                        if !retry_letters.contains(&letter) {
                            retry_letters.push(letter);
                        }
                    }
                }
            }
            thread::sleep(Duration::from_secs(2));
        }
    }

    fn build_volume_folder_sizes(
        letter: char,
        stop: &AtomicBool,
    ) -> anyhow::Result<Option<VolumeFolderSizes>> {
        let root = PathBuf::from(format!("{letter}:\\"));
        if !atlas_win_space::mft_space::supported(&root) {
            return Ok(None);
        }
        let before = ntfs::query_journal(letter)?;
        let started = Instant::now();
        let mft =
            atlas_win_space::mft_space::scan(&root, || !stop.load(Ordering::Acquire), |_, _| {})?;
        if mft.skipped > 0 {
            eprintln!(
                "[{letter}:\\] {} MFT records could not be sized",
                mft.skipped
            );
        }
        let root_id = mft
            .records
            .iter()
            .find(|r| r.directory && r.reference & folder_sizes::RECORD_MASK == 5)
            .map_or(5, |r| r.reference);
        let ledger = folder_sizes::VolumeSizeLedger::from_records(
            mft.records
                .into_iter()
                .map(|r| (r.reference, r.parent, r.directory, r.bytes)),
            root_id,
        );
        eprintln!(
            "[{letter}:\\] MFT $DATA scan + rollup finished in {:.2}s",
            started.elapsed().as_secs_f64()
        );
        let mut entry = VolumeFolderSizes {
            ledger,
            journal_id: before.id,
            next_usn: before.next_usn,
            volume_serial: atlas_win_space::storage::volume_serial(&root).unwrap_or(0),
            pending_size_refs: std::collections::HashMap::new(),
        };
        // An invalid journal checkpoint must not publish a stale ledger.
        if replay_folder_sizes(letter, &mut entry).is_err() {
            return Ok(None);
        }
        Ok(Some(entry))
    }

    fn replay_folder_sizes(
        letter: char,
        entry: &mut VolumeFolderSizes,
    ) -> Result<(), CheckpointError> {
        const REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
        const REASON_DATA_EXTEND: u32 = 0x0000_0002;
        const REASON_DATA_TRUNCATION: u32 = 0x0000_0004;
        const REASON_FILE_CREATE: u32 = 0x0000_0100;
        const REASON_FILE_DELETE: u32 = 0x0000_0200;
        const REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
        const REASON_SIZE_CHANGE: u32 = REASON_DATA_OVERWRITE
            | REASON_DATA_EXTEND
            | REASON_DATA_TRUNCATION
            | REASON_FILE_CREATE
            | REASON_RENAME_NEW_NAME;

        let mut dirty_files = std::collections::HashMap::<u64, u64>::new();
        let journal = ntfs::read_journal(letter, entry.journal_id, entry.next_usn, |rec| {
            if rec.reason & REASON_FILE_DELETE != 0 {
                dirty_files.remove(&rec.file_reference);
                entry.ledger.apply_delete(rec.file_reference);
                // A confirmed deletion clears any pending size retry.
                entry.pending_size_refs.remove(&rec.file_reference);
            } else if rec.is_dir {
                if rec.reason & (REASON_FILE_CREATE | REASON_RENAME_NEW_NAME) != 0 {
                    entry
                        .ledger
                        .apply_dir_upsert(rec.file_reference, rec.parent_reference);
                }
            } else if rec.reason & REASON_SIZE_CHANGE != 0 {
                dirty_files.insert(rec.file_reference, rec.parent_reference);
            }
            true
        })?;
        // Resolve every file with a new size record plus any file whose size
        // was previously unreadable; failed reads are retained for a later pass.
        let mut to_resolve = dirty_files;
        for (file_ref, parent_ref) in entry.pending_size_refs.drain() {
            to_resolve.entry(file_ref).or_insert(parent_ref);
        }
        if !to_resolve.is_empty() {
            if let Some(root_handle) = folder_sizes::VolumeRootHandle::open(letter) {
                for (file_ref, parent_ref) in to_resolve {
                    if let Some(size) = root_handle.file_size_by_id(file_ref) {
                        entry.ledger.apply_file_upsert(file_ref, parent_ref, size);
                    } else {
                        // The size could not be read yet; retry on a later pass.
                        entry.pending_size_refs.insert(file_ref, parent_ref);
                    }
                }
            } else {
                // Without a volume handle no size can be read; retain the
                // files for a later pass.
                for (file_ref, parent_ref) in to_resolve {
                    entry.pending_size_refs.insert(file_ref, parent_ref);
                }
            }
        }
        entry.next_usn = journal.next_usn;
        Ok(())
    }

    fn path_drive_letter(path: &Path) -> Option<char> {
        let s = path.to_string_lossy();
        let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            Some((bytes[0] as char).to_ascii_uppercase())
        } else {
            None
        }
    }

    fn query_folder_sizes(state: &State, paths: &[PathBuf]) -> Vec<Option<u64>> {
        let map = state.folder_sizes.read().unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            return vec![None; paths.len()];
        }
        paths
            .iter()
            .map(|path| {
                let letter = path_drive_letter(path)?;
                let vol = map.get(&letter)?;
                let (serial, file_id) = folder_sizes::path_volume_and_file_id(path)?;
                // File IDs are only meaningful with their volume identity: a
                // path below a mount point (e.g. `C:\Mount`) can carry another
                // volume's record numbers, which must not hit this ledger.
                if vol.volume_serial == 0 || serial != vol.volume_serial {
                    return None;
                }
                vol.ledger.dir_size(file_id)
            })
            .collect()
    }

    /// Folder totals for one pipe caller. The pipe is open to every local
    /// authenticated user, but this service runs elevated: the caller's own
    /// filesystem permissions and the private-path policy must be enforced
    /// before a raw-volume total is returned, instead of relying on the
    /// service account's access. Authorization is established by
    /// impersonating the pipe client and proving the caller can list the
    /// requested directory; any path whose authorization cannot be
    /// established is answered with a miss.
    fn folder_sizes_for_caller(pipe: HANDLE, state: &State, paths: &[PathBuf]) -> Vec<Option<u64>> {
        let authorized: Vec<bool> = if unsafe { ImpersonateNamedPipeClient(pipe) } != 0 {
            let result = paths
                .iter()
                .map(|path| {
                    !atlas_core::vault::is_private_path(path) && std::fs::read_dir(path).is_ok()
                })
                .collect();
            unsafe {
                RevertToSelf();
            }
            result
        } else {
            vec![false; paths.len()]
        };
        let mut sizes = query_folder_sizes(state, paths);
        for (size, allowed) in sizes.iter_mut().zip(authorized.iter()) {
            if !allowed {
                *size = None;
            }
        }
        sizes
    }

    fn is_permission_denied(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<io::Error>()
                .is_some_and(|io_err| io_err.kind() == io::ErrorKind::PermissionDenied)
        })
    }

    fn load_or_build(
        letter: char,
        data_dir: &Path,
        stop: &AtomicBool,
    ) -> anyhow::Result<MappedVolume> {
        let user_dir = user_data_directory();
        let candidates = [index_path(data_dir, letter), index_path(&user_dir, letter)];
        for path in &candidates {
            if !path.exists() {
                continue;
            }
            let load_started = Instant::now();
            if let Ok(mut index) = MappedVolume::open(path) {
                let count = index.len();
                eprintln!(
                    "[{letter}:\\] loaded {count} persisted records in {:.2}s",
                    load_started.elapsed().as_secs_f64()
                );
                let replay_started = Instant::now();
                match replay_mapped(letter, &mut index) {
                    Ok(()) => {
                        eprintln!(
                            "[{letter}:\\] replayed pending USN changes in {:.3}s",
                            replay_started.elapsed().as_secs_f64()
                        );
                        return Ok(index);
                    }
                    Err(CheckpointError::Io(err)) => {
                        eprintln!(
                            "[{letter}:\\] continuing with persisted records (USN replay unavailable: {err})"
                        );
                        return Ok(index);
                    }
                    Err(err) => {
                        eprintln!("[{letter}:\\] journal error ({err:?}), rebuilding");
                    }
                }
            }
        }
        let path = index_path(data_dir, letter);
        // One-time migration from the schema-v1 JSON produced by development builds.
        let legacy = data_dir.join(format!("index-{}.json", letter.to_ascii_uppercase()));
        if let Ok(bytes) = fs::read(&legacy) {
            if let Ok(mut index) = serde_json::from_slice::<VolumeIndex>(&bytes) {
                eprintln!("[{letter}:\\] migrating legacy JSON snapshot to compact binary");
                if replay(letter, &mut index).is_ok() {
                    save_index(&index, &path)?;
                    let _ = fs::remove_file(&legacy);
                    drop(index);
                    return MappedVolume::open(&path);
                }
            }
        }
        match rebuild(letter, &path) {
            Ok(index) => {
                drop(index);
                MappedVolume::open(&path)
            }
            Err(error) if is_permission_denied(&error) => {
                eprintln!(
                    "[{letter}:\\] NTFS MFT access denied (not elevated); falling back to directory crawl"
                );
                let Some(index) = build_walk_volume_index(letter, stop) else {
                    anyhow::bail!("directory crawl cancelled");
                };
                save_and_open_crawl(letter, data_dir, index)
            }
            Err(error) => Err(error),
        }
    }

    fn save_and_open_crawl(
        letter: char,
        data_dir: &Path,
        index: VolumeIndex,
    ) -> anyhow::Result<MappedVolume> {
        let primary = index_path(data_dir, letter);
        match save_index(&index, &primary) {
            Ok(()) => {
                drop(index);
                MappedVolume::open(&primary)
            }
            Err(error) if is_permission_denied(&error) => {
                let fallback_dir = user_data_directory();
                fs::create_dir_all(&fallback_dir)?;
                let fallback = index_path(&fallback_dir, letter);
                save_index(&index, &fallback)?;
                drop(index);
                MappedVolume::open(&fallback)
            }
            Err(error) => Err(error),
        }
    }

    fn is_walk_skipped(name: &str) -> bool {
        name.eq_ignore_ascii_case("$recycle.bin")
            || name.eq_ignore_ascii_case("system volume information")
    }

    fn is_walk_pruned(name: &str) -> bool {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "windows"
                | "winsxs"
                | "recovery"
                | "msocache"
                | "perflogs"
                | "node_modules"
                | "target"
                | ".git"
                | "__pycache__"
                | ".venv"
                | "venv"
                | "package cache"
                | "crashdumps"
                | "code cache"
                | "gpucache"
                | "shader cache"
                | "dawngraphitecache"
                | "dawncache"
        )
    }

    fn build_walk_volume_index(letter: char, stop: &AtomicBool) -> Option<VolumeIndex> {
        let root = PathBuf::from(format!("{letter}:\\"));
        crawl_directory_tree(&format!("{letter}:"), &root, stop)
    }

    fn crawl_directory_tree(
        volume_label: &str,
        root: &Path,
        stop: &AtomicBool,
    ) -> Option<VolumeIndex> {
        const ROOT_ID: u64 = 5;
        const MAX_WALK_DEPTH: usize = 10;
        const MAX_WALK_RECORDS: usize = 400_000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        let started = Instant::now();
        let mut records = Vec::with_capacity(4_096);
        records.push(FileRecord {
            id: ROOT_ID,
            parent: ROOT_ID,
            name: String::new(),
            is_dir: true,
            size: 0,
            modified: None,
        });
        let mut next_id = ROOT_ID + 1;
        let mut pending = VecDeque::from([(root.to_path_buf(), ROOT_ID, 0_usize)]);

        while let Some((dir, parent_id, depth)) = pending.pop_front() {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            if records.len() >= MAX_WALK_RECORDS {
                break;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if records.len() >= MAX_WALK_RECORDS {
                    break;
                }
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_walk_skipped(&name) {
                    continue;
                }
                let is_dir = file_type.is_dir();
                let id = next_id;
                next_id += 1;
                records.push(FileRecord {
                    id,
                    parent: parent_id,
                    name: name.clone(),
                    is_dir,
                    size: if is_dir { 0 } else { metadata.len() },
                    modified: None,
                });
                if is_dir && depth < MAX_WALK_DEPTH && !is_walk_pruned(&name) {
                    pending.push_back((entry.path(), id, depth + 1));
                }
            }
        }
        eprintln!(
            "[{volume_label}\\] crawl complete: {} records in {:.2}s",
            records.len(),
            started.elapsed().as_secs_f64()
        );
        // journal_id = 0 marks a non-MFT snapshot so an elevated service
        // immediately sees JournalChanged and upgrades to the full NTFS MFT.
        let mut index = VolumeIndex::new(volume_label.to_owned(), 0, 0, ROOT_ID);
        index.replace_records(records);
        Some(index)
    }

    fn replay_mapped(letter: char, index: &mut MappedVolume) -> Result<(), CheckpointError> {
        let state = ntfs::read_journal(letter, index.journal_id, index.next_usn, |record| {
            index.apply(record);
            true
        })?;
        index.next_usn = state.next_usn;
        Ok(())
    }

    fn rebuild(letter: char, path: &Path) -> anyhow::Result<VolumeIndex> {
        let total_started = Instant::now();
        let before = ntfs::query_journal(letter)?;
        let mut records = Vec::new();
        let mft_started = Instant::now();
        ntfs::enumerate_mft(letter, |record| {
            records.push(FileRecord {
                id: record.file_reference,
                parent: record.parent_reference,
                name: record.name,
                is_dir: record.is_dir,
                size: 0,
                modified: None,
            });
            let count = records.len();
            if count % 100_000 == 0 {
                let elapsed = mft_started.elapsed().as_secs_f64();
                eprintln!(
                    "[{letter}:\\] MFT {count:>9} records | {:>10.0} records/s | {:>6.2}s",
                    count as f64 / elapsed.max(f64::EPSILON),
                    elapsed
                );
            }
            true
        })?;
        let mft_elapsed = mft_started.elapsed();
        eprintln!(
            "[{letter}:\\] MFT complete: {} records in {:.2}s ({:.0} records/s)",
            records.len(),
            mft_elapsed.as_secs_f64(),
            records.len() as f64 / mft_elapsed.as_secs_f64().max(f64::EPSILON)
        );
        let root_id = records
            .iter()
            .find(|record| record.id & 0x0000_FFFF_FFFF_FFFF == 5)
            .map(|record| record.id)
            .unwrap_or(5);
        let mut index = VolumeIndex::new(format!("{letter}:"), before.id, before.next_usn, root_id);
        index.replace_records(records);
        let replay_started = Instant::now();
        replay(letter, &mut index)
            .map_err(|error| anyhow::anyhow!("journal changed during rebuild: {error:?}"))?;
        eprintln!(
            "[{letter}:\\] USN catch-up complete in {:.3}s",
            replay_started.elapsed().as_secs_f64()
        );
        let save_started = Instant::now();
        save_index(&index, path)?;
        eprintln!(
            "[{letter}:\\] snapshot written in {:.2}s; total initial index {:.2}s",
            save_started.elapsed().as_secs_f64(),
            total_started.elapsed().as_secs_f64()
        );
        Ok(index)
    }

    fn replay(
        letter: char,
        index: &mut VolumeIndex,
    ) -> Result<Vec<(u64, String)>, CheckpointError> {
        let mut additions = Vec::new();
        let state = ntfs::read_journal(letter, index.journal_id, index.next_usn, |record| {
            let change = ChangeRecord {
                id: record.file_reference,
                parent: record.parent_reference,
                name: record.name,
                is_dir: record.is_dir,
                reason: record.reason,
            };
            if change.reason
                & (atlas_core::search::volume_index::REASON_FILE_CREATE
                    | atlas_core::search::volume_index::REASON_RENAME_NEW_NAME)
                != 0
            {
                additions.push((change.id, change.name.clone()));
            }
            index.apply(change);
            true
        })?;
        index.next_usn = state.next_usn;
        Ok(additions)
    }

    fn save_index(index: &VolumeIndex, path: &Path) -> anyhow::Result<()> {
        let temporary = path.with_extension("tmp");
        let file = fs::File::create(&temporary)?;
        let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);
        index.write_binary(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        let from: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn serve_pipe(state: Arc<State>, stop: &AtomicBool) -> anyhow::Result<()> {
        serve_pipe_at(state, stop, PIPE_PATH)
    }

    fn serve_pipe_at(state: Arc<State>, stop: &AtomicBool, pipe_path: &str) -> anyhow::Result<()> {
        let wide: Vec<u16> = OsStr::new(pipe_path).encode_wide().chain(Some(0)).collect();
        let sddl: Vec<u16> = OsStr::new("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)")
            .encode_wide()
            .chain(Some(0))
            .collect();
        while !stop.load(Ordering::Acquire) {
            let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            let security = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.cast(),
                bInheritHandle: 0,
            };
            let pipe = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_MESSAGE
                        | PIPE_READMODE_MESSAGE
                        | PIPE_WAIT
                        | PIPE_REJECT_REMOTE_CLIENTS,
                    16,
                    64 * 1024,
                    64 * 1024,
                    1000,
                    &security,
                )
            };
            unsafe {
                LocalFree(descriptor.cast());
            }
            if pipe == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error().into());
            }
            let connected = unsafe { ConnectNamedPipe(pipe, null_mut()) } != 0
                || io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32);
            if connected {
                let client_state = state.clone();
                let pipe_value = pipe as isize;
                thread::spawn(move || {
                    let pipe = pipe_value as HANDLE;
                    handle_client(pipe, &client_state);
                    unsafe {
                        DisconnectNamedPipe(pipe);
                        CloseHandle(pipe);
                    }
                });
            } else {
                unsafe {
                    DisconnectNamedPipe(pipe);
                    CloseHandle(pipe);
                }
            }
        }
        Ok(())
    }

    fn handle_client(pipe: HANDLE, state: &State) {
        let mut input = vec![0_u8; 64 * 1024];
        let mut read = 0;
        if unsafe {
            ReadFile(
                pipe,
                input.as_mut_ptr(),
                input.len() as u32,
                &mut read,
                null_mut(),
            )
        } == 0
        {
            return;
        }
        let response = match serde_json::from_slice::<ServiceRequest>(&input[..read as usize]) {
            Ok(ServiceRequest::Hello { protocol }) if protocol == PROTOCOL_VERSION => {
                ServiceResponse::Hello {
                    protocol: PROTOCOL_VERSION,
                    schema: 1,
                }
            }
            Ok(ServiceRequest::Hello { .. }) => {
                ServiceResponse::Error("incompatible protocol".into())
            }
            Ok(ServiceRequest::Status) => ServiceResponse::Status(
                state
                    .progress
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            Ok(ServiceRequest::Search(query)) => {
                if state
                    .volumes
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
                {
                    ServiceResponse::Error("search index unavailable".into())
                } else {
                    ServiceResponse::Search(execute_search(state, &query))
                }
            }
            Ok(ServiceRequest::FolderSizes(paths)) => {
                ServiceResponse::FolderSizes(folder_sizes_for_caller(pipe, state, &paths))
            }
            Err(error) => ServiceResponse::Error(error.to_string()),
        };
        let Ok(bytes) = serde_json::to_vec(&response) else {
            return;
        };
        let mut written = 0;
        unsafe {
            if WriteFile(
                pipe,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut written,
                null_mut(),
            ) != 0
            {
                // DisconnectNamedPipe discards unread replies. Wait until the
                // client consumes this message before releasing its instance.
                FlushFileBuffers(pipe);
            }
        }
    }

    fn execute_search(state: &State, query: &SearchQuery) -> SearchBatch {
        // Client generations identify replies within one app session. They can
        // restart at zero or overlap another client's counter, so cancellation
        // must use the service's own request order.
        let request_id = state.latest_query.fetch_add(1, Ordering::AcqRel) + 1;
        let _gate = state
            .search_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.latest_query.load(Ordering::Acquire) != request_id {
            return SearchBatch {
                generation: query.generation,
                results: Vec::new(),
                complete: false,
            };
        }
        search_index(state, query, request_id)
    }

    fn search_index(state: &State, query: &SearchQuery, request_id: u64) -> SearchBatch {
        let started = Instant::now();
        let volumes = state.volumes.read().unwrap_or_else(|e| e.into_inner());
        let candidate_limit = query
            .offset
            .saturating_add(query.limit.max(1))
            .saturating_mul(4)
            .max(256);
        let mut candidates = BinaryHeap::<Reverse<(i64, char, u64)>>::new();
        let mut canceled = false;
        let mut name_examined = 0_usize;
        let mut path_examined = 0_usize;
        let name_budget = if query.interactive {
            match query.text.chars().count() {
                0 | 1 => 25_000,
                2 => 75_000,
                3 => 125_000,
                _ => usize::MAX,
            }
        } else {
            usize::MAX
        };
        let mut name_budget_exhausted = false;
        let required_mask = mapped_index::ascii_mask(query.text.as_bytes());
        let compact_query: String = query
            .text
            .chars()
            .filter(|character| character.is_alphanumeric())
            .collect();
        let include_path = compact_query.chars().count() >= 4;
        let cached_matches = {
            let cache = state
                .search_cache
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (query.text.len() > cache.text.len()
                && query.text.starts_with(&cache.text)
                && query.scope == cache.scope
                && query.filters == cache.filters
                && !cache.matches.is_empty())
            .then(|| cache.matches.clone())
        };
        const MAX_INCREMENTAL_MATCHES: usize = 250_000;
        let mut incremental_matches = Vec::new();
        let mut incremental_overflow = false;
        let mut navigation_noise = std::collections::HashMap::new();
        {
            let mut consider = |letter: char, record: mapped_index::RecordRef<'_>| {
                if name_examined >= name_budget {
                    name_budget_exhausted = true;
                    return false;
                }
                name_examined += 1;
                if state.latest_query.load(Ordering::Acquire) != request_id {
                    canceled = true;
                    return false;
                }
                if !query.filters.categories.is_empty() {
                    let category = if record.is_dir {
                        SearchCategory::Folder
                    } else {
                        SearchCategory::File
                    };
                    if !query.filters.categories.contains(&category) {
                        return true;
                    }
                }
                if query.filters.min_size.is_some_and(|min| record.size < min)
                    || query.filters.max_size.is_some_and(|max| record.size > max)
                {
                    return true;
                }
                let Some(score) = score_name(&record.name, &query.text) else {
                    return true;
                };
                if !incremental_overflow {
                    if incremental_matches.len() < MAX_INCREMENTAL_MATCHES {
                        incremental_matches.push((letter, record.id));
                    } else {
                        incremental_matches.clear();
                        incremental_overflow = true;
                    }
                }
                let score = if query.interactive {
                    let noise = volumes
                        .iter()
                        .find(|(candidate, _)| *candidate == letter)
                        .map_or(0, |(_, volume)| {
                            record_navigation_noise(
                                volume,
                                letter,
                                record.id,
                                &query.text,
                                &mut navigation_noise,
                            )
                        });
                    score - i64::from(noise) * 5_000
                } else {
                    score
                };
                insert_candidate(&mut candidates, candidate_limit, score, letter, record.id);
                true
            };

            if let Some(cached_matches) = cached_matches {
                for (letter, id) in cached_matches {
                    let Some((_, volume)) =
                        volumes.iter().find(|(candidate, _)| *candidate == letter)
                    else {
                        continue;
                    };
                    let Some(record) = volume.record(id) else {
                        continue;
                    };
                    if !consider(letter, record) {
                        break;
                    }
                }
            } else {
                for (letter, volume) in volumes.iter() {
                    let mut visit = |record: mapped_index::RecordRef<'_>| consider(*letter, record);
                    volume.for_each_name_candidate(required_mask, &mut visit);
                    if state.latest_query.load(Ordering::Acquire) != request_id {
                        break;
                    }
                }
            }
        }
        if !canceled
            && !name_budget_exhausted
            && !incremental_overflow
            && query.text.chars().count() >= 2
        {
            let mut cache = state
                .search_cache
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            cache.text.clone_from(&query.text);
            cache.scope.clone_from(&query.scope);
            cache.filters.clone_from(&query.filters);
            cache.matches = incremental_matches;
        }
        let name_elapsed = started.elapsed();
        // Name matches are preferred. Only pay for a full-path recovery pass when
        // they cannot fill the requested page; this keeps ordinary typing fast
        // while still supporting concatenated component queries such as
        // "fzemiskyblock".
        if include_path && candidates.len() < query.offset.saturating_add(query.limit.max(1)) {
            let characters: Vec<char> = compact_query.chars().collect();
            let mut suffix_lengths: Vec<_> = [8_usize, 6, 4, 3]
                .into_iter()
                .map(|length| length.min(characters.len()))
                .collect();
            suffix_lengths.sort_unstable_by(|left, right| right.cmp(left));
            suffix_lengths.dedup();
            let mut checked = HashSet::new();
            for suffix_length in suffix_lengths {
                let suffix: String = characters[characters.len() - suffix_length..]
                    .iter()
                    .collect();
                let suffix_mask = mapped_index::ascii_mask(suffix.as_bytes());
                for (letter, volume) in volumes.iter() {
                    let root = PathBuf::from(format!("{letter}:\\"));
                    let mut visit = |record: mapped_index::RecordRef<'_>| {
                        path_examined += 1;
                        if state.latest_query.load(Ordering::Acquire) != request_id {
                            canceled = true;
                            return false;
                        }
                        if !checked.insert((*letter, record.id))
                            || score_name(&record.name, &suffix).is_none()
                        {
                            return true;
                        }
                        if !query.filters.categories.is_empty() {
                            let category = if record.is_dir {
                                SearchCategory::Folder
                            } else {
                                SearchCategory::File
                            };
                            if !query.filters.categories.contains(&category) {
                                return true;
                            }
                        }
                        if query.filters.min_size.is_some_and(|min| record.size < min)
                            || query.filters.max_size.is_some_and(|max| record.size > max)
                        {
                            return true;
                        }
                        let Some(path) = volume.path_for(record.id, &root) else {
                            return true;
                        };
                        let Some(score) = score_path(&path, &compact_query) else {
                            return true;
                        };
                        let score = if query.interactive {
                            score
                                - i64::from(atlas_core::search::navigation::path_noise(
                                    &path,
                                    &query.text,
                                )) * 5_000
                        } else {
                            score
                        };
                        insert_candidate(
                            &mut candidates,
                            candidate_limit,
                            score,
                            *letter,
                            record.id,
                        );
                        true
                    };
                    volume.for_each_name_candidate(suffix_mask, &mut visit);
                    if canceled {
                        break;
                    }
                }
                if canceled || candidates.len() >= query.offset.saturating_add(query.limit.max(1)) {
                    break;
                }
            }
        }
        let path_elapsed = started.elapsed().saturating_sub(name_elapsed);
        let rank_started = Instant::now();
        let mut ranked: Vec<_> = candidates.into_iter().map(|value| value.0).collect();
        let candidate_count = ranked.len();
        ranked.sort_unstable_by(|left, right| right.0.cmp(&left.0));
        let rank_elapsed = rank_started.elapsed();
        let materialize_started = Instant::now();
        let mut results = Vec::with_capacity(query.limit.max(1));
        let mut reported_path_failure = false;
        for (score, letter, id) in ranked {
            let Some((_, volume)) = volumes.iter().find(|(candidate, _)| *candidate == letter)
            else {
                continue;
            };
            let Some(record) = volume.record(id) else {
                continue;
            };
            let root = PathBuf::from(format!("{letter}:\\"));
            let Some(path) = volume.path_for(id, &root) else {
                if !reported_path_failure {
                    eprintln!(
                    "[search] unresolved path: volume={letter}: id={} parent={} root={} name={:?}",
                    record.id, record.parent, volume.root_id, record.name
                );
                    reported_path_failure = true;
                }
                continue;
            };
            if !matches!(&query.scope, SearchScope::Everything) {
                let scope = match &query.scope {
                    SearchScope::Volume(path)
                    | SearchScope::Folder(path)
                    | SearchScope::Location(path) => path,
                    SearchScope::Everything => unreachable!(),
                };
                if !path.starts_with(scope) {
                    continue;
                }
            }
            if !record.is_dir && !query.filters.extensions.is_empty() {
                let extension = path
                    .extension()
                    .map(|value| value.to_string_lossy().to_lowercase());
                if !query.filters.extensions.iter().any(|value| {
                    extension.as_deref()
                        == Some(value.trim_start_matches('.').to_lowercase().as_str())
                }) {
                    continue;
                }
            }
            if atlas_core::vault::is_private_path(&path) {
                continue;
            }
            results.push(SearchResult {
                path,
                is_dir: record.is_dir,
                size: record.size,
                modified: record.modified,
                origin: SearchOrigin::WindowsService,
                score,
            });
            if results.len() >= query.offset.saturating_add(query.limit.max(1)) {
                break;
            }
        }
        results.sort_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| left.path.cmp(&right.path))
        });
        let results: Vec<SearchResult> = results
            .into_iter()
            .skip(query.offset)
            .take(query.limit.max(1))
            .collect();
        eprintln!(
            "[search] {:?}: examined {name_examined} names + {path_examined} path candidates; \
         kept {candidate_count}, {} results in {:.1}ms \
         [name {:.1} | path {:.1} | rank {:.1} | materialize {:.1}]",
            query.text,
            results.len(),
            started.elapsed().as_secs_f64() * 1_000.0,
            name_elapsed.as_secs_f64() * 1_000.0,
            path_elapsed.as_secs_f64() * 1_000.0,
            rank_elapsed.as_secs_f64() * 1_000.0,
            materialize_started.elapsed().as_secs_f64() * 1_000.0,
        );
        SearchBatch {
            generation: query.generation,
            results,
            complete: !canceled,
        }
    }

    fn insert_candidate(
        candidates: &mut BinaryHeap<Reverse<(i64, char, u64)>>,
        limit: usize,
        score: i64,
        letter: char,
        id: u64,
    ) {
        let candidate = Reverse((score, letter, id));
        if candidates.len() < limit {
            candidates.push(candidate);
        } else if candidates
            .peek()
            .is_some_and(|worst| candidate.0 .0 > worst.0 .0)
        {
            candidates.pop();
            candidates.push(candidate);
        }
    }

    /// Classify ancestors from the mapped catalog, with no filesystem I/O. Cache
    /// shared parents so histories containing thousands of matches stay cheap.
    fn record_navigation_noise(
        volume: &MappedVolume,
        letter: char,
        id: u64,
        query: &str,
        cache: &mut std::collections::HashMap<(char, u64), u8>,
    ) -> u8 {
        let mut current = id;
        let mut chain = Vec::new();
        let mut inherited = 2;
        const RECORD_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
        for _ in 0..128 {
            if current & RECORD_NUMBER_MASK == volume.root_id & RECORD_NUMBER_MASK {
                inherited = 0;
                break;
            }
            if let Some(&noise) = cache.get(&(letter, current)) {
                inherited = noise;
                break;
            }
            let Some(record) = volume.record(current) else {
                break;
            };
            chain.push((
                current,
                atlas_core::search::navigation::component_noise(record.name, query),
            ));
            current = record.parent;
        }
        for (id, noise) in chain.into_iter().rev() {
            inherited = inherited.max(noise);
            cache.insert((letter, id), inherited);
        }
        inherited
    }

    fn score_path(path: &Path, query: &str) -> Option<i64> {
        let compact_path: String = path
            .to_string_lossy()
            .chars()
            .filter(|character| character.is_alphanumeric())
            .collect();
        score_name(&compact_path, query).map(|score| score - 600)
    }

    fn score_name(name: &str, query: &str) -> Option<i64> {
        if query.is_empty() {
            return Some(0);
        }
        let sensitive = query.bytes().any(|byte| byte.is_ascii_uppercase());
        if name.is_ascii() && query.is_ascii() {
            return score_ascii_name(name.as_bytes(), query.as_bytes(), sensitive);
        }
        let candidate = atlas_core::search::navigation::normalized_name(name, sensitive);
        let needle = atlas_core::search::navigation::normalized_name(query, sensitive);
        if candidate == needle {
            return Some(4_000);
        }
        if candidate.starts_with(&needle) {
            return Some(3_000 - candidate.len() as i64);
        }
        if candidate.contains(&needle) {
            return Some(2_000 - candidate.len() as i64);
        }
        if candidate.len().abs_diff(needle.len()) <= 2 {
            if let Some(distance) =
                damerau_distance_at_most_two(candidate.as_bytes(), needle.as_bytes())
            {
                return Some(1_500 - i64::from(distance) * 100 - candidate.len() as i64);
            }
        }
        let mut chars = candidate.chars();
        needle
            .chars()
            .all(|wanted| chars.any(|found| found == wanted))
            .then_some(1_000 - candidate.len() as i64)
    }

    fn score_ascii_name(name: &[u8], query: &[u8], sensitive: bool) -> Option<i64> {
        let equal = |left: u8, right: u8| {
            let is_separator = |byte: u8| byte.is_ascii_whitespace() || matches!(byte, b'-' | b'_');
            if is_separator(left) && is_separator(right) {
                return true;
            }
            if sensitive {
                left == right
            } else {
                left.eq_ignore_ascii_case(&right)
            }
        };
        if name.len() == query.len() && name.iter().zip(query).all(|(&a, &b)| equal(a, b)) {
            return Some(4_000);
        }
        if name.len() >= query.len()
            && name[..query.len()]
                .iter()
                .zip(query)
                .all(|(&a, &b)| equal(a, b))
        {
            return Some(3_000 - name.len() as i64);
        }
        if !query.is_empty()
            && name
                .windows(query.len())
                .any(|window| window.iter().zip(query).all(|(&a, &b)| equal(a, b)))
        {
            return Some(2_000 - name.len() as i64);
        }
        if name.len().abs_diff(query.len()) <= 2 {
            let mut folded_name = [0_u8; 64];
            let mut folded_query = [0_u8; 64];
            if name.len() <= 63 && query.len() <= 63 {
                for (target, &byte) in folded_name.iter_mut().zip(name) {
                    *target = if sensitive {
                        byte
                    } else {
                        byte.to_ascii_lowercase()
                    };
                }
                for (target, &byte) in folded_query.iter_mut().zip(query) {
                    *target = if sensitive {
                        byte
                    } else {
                        byte.to_ascii_lowercase()
                    };
                }
                if let Some(distance) = damerau_distance_at_most_two(
                    &folded_name[..name.len()],
                    &folded_query[..query.len()],
                ) {
                    return Some(1_500 - i64::from(distance) * 100 - name.len() as i64);
                }
            }
        }
        let mut position = 0;
        for &wanted in query {
            let offset = name[position..]
                .iter()
                .position(|&found| equal(found, wanted))?;
            position += offset + 1;
        }
        Some(1_000 - name.len() as i64)
    }

    fn damerau_distance_at_most_two(left: &[u8], right: &[u8]) -> Option<u8> {
        if left.len() > 63 || right.len() > 63 {
            return None;
        }
        let mut previous_previous = [0_usize; 64];
        let mut previous = [0_usize; 64];
        let mut current = [0_usize; 64];
        for (index, value) in previous.iter_mut().take(right.len() + 1).enumerate() {
            *value = index;
        }
        for i in 1..=left.len() {
            current[0] = i;
            let mut row_min = i;
            for j in 1..=right.len() {
                let cost = usize::from(left[i - 1] != right[j - 1]);
                current[j] = (previous[j] + 1)
                    .min(current[j - 1] + 1)
                    .min(previous[j - 1] + cost);
                if i > 1 && j > 1 && left[i - 1] == right[j - 2] && left[i - 2] == right[j - 1] {
                    current[j] = current[j].min(previous_previous[j - 2] + 1);
                }
                row_min = row_min.min(current[j]);
            }
            if row_min > 2 {
                return None;
            }
            previous_previous = previous;
            previous = current;
        }
        (previous[right.len()] <= 2).then_some(previous[right.len()] as u8)
    }

    fn set_progress(state: &State, letter: char, status: SearchBackendStatus, indexed: u64) {
        let source = format!("{letter}:\\");
        match &status {
            SearchBackendStatus::Loading => eprintln!("[{source}] reading NTFS MFT..."),
            SearchBackendStatus::Ready => eprintln!("[{source}] ready: {indexed} records"),
            SearchBackendStatus::Disconnected => eprintln!("[{source}] disconnected"),
            SearchBackendStatus::Fallback => eprintln!("[{source}] fallback"),
            SearchBackendStatus::Error(error) => eprintln!("[{source}] error: {error}"),
        }
        let mut progress = state.progress.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = progress.iter_mut().find(|item| item.source == source) {
            existing.status = status;
            existing.indexed = indexed;
        } else {
            progress.push(SearchProgress {
                source,
                status,
                indexed,
                total: None,
            });
        }
    }

    fn portable_data_directory() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let exe_dir = exe.parent()?;
        ["portable", "portable.txt", "atlas-portable"]
            .iter()
            .any(|marker| exe_dir.join(marker).is_file())
            .then(|| exe_dir.join("data").join("search"))
    }
    fn data_directory() -> PathBuf {
        if let Some(portable) = portable_data_directory() {
            return portable;
        }
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("Atlas")
            .join("Search")
    }
    fn user_data_directory() -> PathBuf {
        if let Some(portable) = portable_data_directory() {
            return portable;
        }
        dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Atlas")
            .join("Search")
    }
    fn index_path(directory: &Path, letter: char) -> PathBuf {
        directory.join(format!("index-{}.atlasidx", letter.to_ascii_uppercase()))
    }
    fn is_ntfs_drive(letter: char) -> bool {
        use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
        let root = format!(r"{letter}:\\");
        let wide: Vec<u16> = OsStr::new(&root).encode_wide().chain(Some(0)).collect();
        let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
        // 2 = DRIVE_REMOVABLE, 3 = DRIVE_FIXED
        if drive_type != 2 && drive_type != 3 {
            return false;
        }
        let mut fs_name = [0u16; 32];
        let ok = unsafe {
            GetVolumeInformationW(
                wide.as_ptr(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            )
        };
        if ok == 0 {
            return false;
        }
        let len = fs_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name.len());
        let name = String::from_utf16_lossy(&fs_name[..len]);
        name.eq_ignore_ascii_case("NTFS")
    }

    fn drive_letters() -> Vec<char> {
        let mask = unsafe { GetLogicalDrives() };
        let data_dir = data_directory();
        (0..26)
            .filter(|bit| mask & (1 << bit) != 0)
            .map(|bit| (b'A' + bit) as char)
            .filter(|&letter| is_ntfs_drive(letter) || index_path(&data_dir, letter).exists())
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pipe_reply_is_delivered_when_the_client_waits_before_reading() {
            use std::io::{Read as _, Write as _};
            let pipe_path = format!(r"\\.\pipe\AtlasSearchReplyTest-{}", std::process::id());
            let stop = Arc::new(AtomicBool::new(false));
            let server_stop = stop.clone();
            let server_path = pipe_path.clone();
            let (finished, completion) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let result = serve_pipe_at(Arc::new(State::default()), &server_stop, &server_path);
                let _ = finished.send(result);
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut client = loop {
                if let Ok(client) = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&pipe_path)
                {
                    break client;
                }
                assert!(
                    Instant::now() < deadline,
                    "test pipe did not become available"
                );
                thread::sleep(Duration::from_millis(10));
            };
            client.write_all(br#"{"Hello":{"protocol":1}}"#).unwrap();
            thread::sleep(Duration::from_millis(50));
            let mut buffer = [0; 4096];
            let read = client.read(&mut buffer).unwrap();
            assert!(matches!(
                serde_json::from_slice::<ServiceResponse>(&buffer[..read]).unwrap(),
                ServiceResponse::Hello {
                    protocol: 1,
                    schema: 1
                }
            ));
            drop(client);
            stop_pipe_server(&stop, &pipe_path);
            completion
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
        }

        #[test]
        fn stopping_an_idle_pipe_server_does_not_need_another_client() {
            let pipe_path = format!(r"\\.\pipe\AtlasSearchStopTest-{}", std::process::id());
            let stop = Arc::new(AtomicBool::new(false));
            let server_stop = stop.clone();
            let server_path = pipe_path.clone();
            let (finished, completion) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let result = serve_pipe_at(Arc::new(State::default()), &server_stop, &server_path);
                let _ = finished.send(result);
            });
            let wide: Vec<u16> = OsStr::new(&pipe_path)
                .encode_wide()
                .chain(Some(0))
                .collect();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if unsafe { windows_sys::Win32::System::Pipes::WaitNamedPipeW(wide.as_ptr(), 100) }
                    != 0
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "test pipe did not become available"
                );
                thread::sleep(Duration::from_millis(10));
            }
            stop_pipe_server(&stop, &pipe_path);
            completion
                .recv_timeout(Duration::from_secs(3))
                .expect("idle service remained blocked in ConnectNamedPipe")
                .expect("pipe server failed");
        }

        #[test]
        fn restarted_client_generations_still_return_folder_results() {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory = std::env::temp_dir().join(format!(
                "atlas-search-generation-{}-{stamp}",
                std::process::id()
            ));
            fs::create_dir(&directory).unwrap();
            let path = directory.join("index-C.atlasidx");
            let mut index = VolumeIndex::new("C:".into(), 1, 0, 5);
            index.replace_records([
                FileRecord {
                    id: 5,
                    parent: 5,
                    name: String::new(),
                    is_dir: true,
                    size: 0,
                    modified: None,
                },
                FileRecord {
                    id: 6,
                    parent: (1 << 48) | 5,
                    name: "egui-app".into(),
                    is_dir: true,
                    size: 0,
                    modified: None,
                },
            ]);
            index.apply(atlas_core::search::volume_index::ChangeRecord {
                id: 7,
                parent: (1 << 48) | 5,
                name: ".claude".into(),
                is_dir: true,
                reason: atlas_core::search::volume_index::REASON_FILE_CREATE,
            });
            // More history copies than the candidate heap can keep. Ranking must
            // prefer the real project before the page is truncated.
            for id in 8..308 {
                index.apply(atlas_core::search::volume_index::ChangeRecord {
                    id,
                    parent: 7,
                    name: format!("C--Users-finder-project-OS-Vida-{id}"),
                    is_dir: true,
                    reason: atlas_core::search::volume_index::REASON_FILE_CREATE,
                });
            }
            index.apply(atlas_core::search::volume_index::ChangeRecord {
                id: 308,
                parent: (1 << 48) | 5,
                name: "OS Vida".into(),
                is_dir: true,
                reason: atlas_core::search::volume_index::REASON_FILE_CREATE,
            });
            save_index(&index, &path).unwrap();
            let state = State::default();
            state
                .volumes
                .write()
                .unwrap()
                .push(('C', MappedVolume::open(&path).unwrap()));
            for generation in [1_000, 1, 0, 1] {
                let mut query = SearchQuery::text("egui");
                query.generation = generation;
                query.limit = 1;
                let batch = execute_search(&state, &query);
                assert_eq!(batch.generation, generation);
                assert!(batch.complete);
                assert_eq!(batch.results.len(), 1);
                assert_eq!(batch.results[0].path, PathBuf::from(r"C:\egui-app"));
                assert!(batch.results[0].is_dir);
            }
            let mut query = SearchQuery::text("os-vida");
            query.interactive = true;
            query.limit = 1;
            let batch = execute_search(&state, &query);
            assert!(batch.complete);
            assert_eq!(batch.results[0].path, PathBuf::from(r"C:\OS Vida"));
            drop(state);
            fs::remove_file(path.with_extension("atlasfind2")).unwrap();
            fs::remove_file(path).unwrap();
            fs::remove_dir(directory).unwrap();
        }

        #[test]
        fn fuzzy_name_accepts_lazy_subsequence() {
            assert!(score_name("SkyBlockAnsestral", "skbans").is_some());
            assert!(score_name("SkyBlockAnsestral", "sba").is_some());
            assert!(score_name("SkyBlockAnsestral", "snab").is_none());
        }

        #[test]
        fn compact_path_matches_across_components() {
            assert!(score_path(
                Path::new(r"C:\Users\fzemi\Downloads\SkyBlockAnsestral"),
                "fzemiskyblock"
            )
            .is_some());
        }

        #[test]
        fn directory_crawl_fallback_indexes_projects_and_prunes_heavy_trees() {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("atlas-search-crawl-{}-{stamp}", std::process::id()));
            fs::create_dir_all(root.join("developer").join("egui-app")).unwrap();
            fs::write(
                root.join("developer").join("egui-app").join("Cargo.toml"),
                "[package]",
            )
            .unwrap();
            fs::create_dir_all(root.join("developer").join("node_modules").join("pkg")).unwrap();
            fs::write(
                root.join("developer")
                    .join("node_modules")
                    .join("pkg")
                    .join("ignored.js"),
                "",
            )
            .unwrap();

            let stop = AtomicBool::new(false);
            let index = crawl_directory_tree("F:", &root, &stop).unwrap();
            assert_eq!(index.journal_id, 0);
            let idx_path = root.join("index-F.atlasidx");
            save_index(&index, &idx_path).unwrap();
            drop(index);

            let state = State::default();
            state
                .volumes
                .write()
                .unwrap()
                .push(('F', MappedVolume::open(&idx_path).unwrap()));

            let mut query = SearchQuery::text("egui-app");
            query.limit = 5;
            let batch = execute_search(&state, &query);
            assert!(
                batch
                    .results
                    .iter()
                    .any(|r| r.path == PathBuf::from(r"F:\developer\egui-app") && r.is_dir),
                "expected F:\\developer\\egui-app in crawl results, got {:?}",
                batch.results
            );

            let mut pruned_query = SearchQuery::text("ignored.js");
            pruned_query.limit = 5;
            let pruned_batch = execute_search(&state, &pruned_query);
            assert!(
                pruned_batch.results.is_empty(),
                "files inside node_modules should be pruned during unelevated crawl"
            );

            drop(state);
            let _ = fs::remove_dir_all(&root);
        }
    }
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    windows_impl::main()
}
