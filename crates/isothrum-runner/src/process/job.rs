//! A tool started inside a job object of its own (Windows), the crate's only `unsafe`.
//!
//! `process_wrap`'s `JobObject` created a tool suspended, put it in its job, then resumed it: a
//! process killed in between (Task Manager's End task, a crash, `TerminateProcess`) left the tool
//! suspended in no job, with nothing to resume or end it. Here the kernel creates the tool in its
//! job (`PROC_THREAD_ATTRIBUTE_JOB_LIST`), so there is no moment it is outside it, and the job
//! ends the tool's whole tree when its last handle closes (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`):
//! a tool cut short, and every tool of a process that dies however it dies, end with their trees.
//!
//! The one exception: Windows refuses (`ERROR_ACCESS_DENIED`) to create an app execution alias
//! in a job, such as `winget.exe`, a 0-byte placeholder in `WindowsApps` for a packaged app. Such
//! a tool alone is created the old way, suspended and outside any job, then put in a job of its
//! own in the very next call and only then resumed (a new job: the one the refused start named
//! refuses the alias from then on); one that can't be put in its job is ended before it ran.
//! Its window outside a job is those two calls: this process dying between them, and only then,
//! leaves it suspended in no job. Every other tool keeps the guarantee above.
//! A tool that exited on its own leaves what it started alone: the limit is cleared before the
//! job is closed. The tool inherits its own three standard handles only
//! (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), never another handle of this process.
//!
//! Also whether a process runs ([`process_runs`]), for the store's owner check.
//!
//! Each `unsafe` block is a Win32 call on handles and buffers owned here, with a `SAFETY:` comment
//! saying why it is sound; everything else in the crate keeps `unsafe_code` denied.

use std::ffi::{OsStr, OsString, c_void};
use std::future::Future;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::ExitStatusExt as _;
use std::pin::Pin;
use std::process::ExitStatus;
use std::sync::Arc;

use process_wrap::tokio::ChildWrapper;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::task::JoinHandle;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, HANDLE, HANDLE_FLAG_INHERIT, STILL_ACTIVE, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use super::system::Launch;
use super::win_command;

/// Starts `launch` in a new kill-on-close job, headless, its output piped.
pub(super) fn spawn(mut launch: Launch) -> io::Result<Box<dyn ChildWrapper>> {
    let vars = win_command::environment(std::env::vars_os(), &launch.env);
    let program = win_command::resolve(&launch.program, win_command::path_of(&vars), std::path::Path::is_file)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{} isn't on PATH", launch.program)))?;
    // With `held_stdin`, the write end of its input's pipe stays with the child's handle, which
    // lives until it is waited for.
    let mut held = None;
    let stdin: OwnedHandle = match launch.stdin.take() {
        Some(file) => file.into(),
        None if launch.held_stdin => {
            let (read, write) = std::io::pipe()?;
            held = Some(ChildStdin::from_std(std::process::ChildStdin::from(OwnedHandle::from(write)))?);
            read.into()
        }
        None => std::fs::File::open("NUL")?.into(),
    };
    let (stdout, stdout_end) = std::io::pipe()?;
    let (stderr, stderr_end) = std::io::pipe()?;
    let ends: [OwnedHandle; 3] = [stdin, stdout_end.into(), stderr_end.into()];
    let created = create(&program, &launch, &vars, &ends)?;
    // The tool holds its own ends now: this process's copies go, so its output ends with it.
    drop(ends);
    Ok(Box::new(JobChild {
        pid: created.pid,
        process: Arc::new(created.process),
        job: created.job,
        stdout: Some(ChildStdout::from_std(std::process::ChildStdout::from(OwnedHandle::from(stdout)))?),
        stderr: Some(ChildStderr::from_std(std::process::ChildStderr::from(OwnedHandle::from(stderr)))?),
        stdin: held,
        waiting: None,
        exited: None,
    }))
}

/// A process created: its id, its handle and its job.
struct Created {
    pid: u32,
    process: OwnedHandle,
    job: Job,
}

/// `s` as a NUL-terminated UTF-16 string.
fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// The environment block of `vars`: `name=value` strings, each NUL-terminated, then a NUL.
fn block(vars: &[(OsString, OsString)]) -> Vec<u16> {
    let mut out = Vec::new();
    for (name, value) in vars {
        out.extend(name.encode_wide());
        out.push(u16::from(b'='));
        out.extend(value.encode_wide());
        out.push(0);
    }
    if vars.is_empty() {
        out.push(0);
    }
    out.push(0);
    out
}

/// Creates the tool `program` of `launch` in a new job, `ends` (its stdin, stdout and stderr) the
/// only handles it inherits. Created in its job; an app execution alias Windows won't create that
/// way is created suspended, then put in a job and resumed (the module docs).
fn create(program: &std::path::Path, launch: &Launch, vars: &[(OsString, OsString)], ends: &[OwnedHandle; 3]) -> io::Result<Created> {
    for end in ends {
        inheritable(end)?;
    }
    let start = Start {
        application: wide(program.as_os_str()),
        line: wide(OsStr::new(&win_command::command_line(&program.to_string_lossy(), &launch.args))),
        environment: block(vars),
        cwd: launch.cwd.as_deref().map(|d| wide(d.as_os_str())),
        inherited: ends.each_ref().map(raw),
    };
    let flags = CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT;
    let job = Job::new()?;
    let info = match start.call(Some(&job), flags) {
        Ok(info) => info,
        Err(e) if denied(&e) => return create_then_assign(&start, flags),
        Err(e) => return Err(e),
    };
    drop(own(info.hThread));
    Ok(Created {
        pid: info.dwProcessId,
        process: own(info.hProcess),
        job,
    })
}

/// The fallback for a tool Windows refuses to create in a job (`ERROR_ACCESS_DENIED`): an app
/// execution alias such as `winget.exe`, a placeholder for a packaged app. Created suspended,
/// outside any job, then put in a new job at once and only then resumed (the job the refused
/// start named refuses the alias from then on); a tool that can't be put in its job is ended
/// before it ran. A tool really denied is denied again, and that is the error.
fn create_then_assign(start: &Start, flags: PROCESS_CREATION_FLAGS) -> io::Result<Created> {
    let job = Job::new()?;
    let info = start.call(None, flags | CREATE_SUSPENDED)?;
    let process = own(info.hProcess);
    let thread = own(info.hThread);
    if let Err(e) = job.assign(&process) {
        #[expect(unsafe_code, reason = "TerminateProcess on the suspended tool owned here")]
        // SAFETY: `process` is open, with every right: its creator's handle.
        let ended = unsafe { TerminateProcess(raw(&process), 1) };
        if let Err(end) = ended {
            tracing::warn!(pid = info.dwProcessId, error = %end, "a tool that couldn't be put in its job couldn't be ended: it is left suspended");
        }
        return Err(e);
    }
    #[expect(unsafe_code, reason = "ResumeThread on the suspended tool's thread owned here")]
    // SAFETY: `thread` is open, with every right: its creator's handle.
    let resumed = unsafe { ResumeThread(raw(&thread)) };
    if resumed == u32::MAX {
        // In its job now: the caller's error drops the job, which ends it.
        return Err(io::Error::last_os_error());
    }
    tracing::debug!(pid = info.dwProcessId, "an app execution alias was started suspended, then put in its job");
    Ok(Created {
        pid: info.dwProcessId,
        process,
        job,
    })
}

/// Whether `e`, `CreateProcessW`'s error, is access denied (as the HRESULT it carries).
fn denied(e: &io::Error) -> bool {
    e.raw_os_error() == Some(ERROR_ACCESS_DENIED.to_hresult().0)
}

/// What `CreateProcessW` is given for a tool, kept for a second call.
struct Start {
    application: Vec<u16>,
    line: Vec<u16>,
    environment: Vec<u16>,
    cwd: Option<Vec<u16>>,
    /// Its stdin, stdout and stderr, the only handles it inherits.
    inherited: [HANDLE; 3],
}

impl Start {
    /// Creates the tool with `flags`, in `job` when there is one: the two handles the call opened.
    fn call(&self, job: Option<&Job>, flags: PROCESS_CREATION_FLAGS) -> io::Result<PROCESS_INFORMATION> {
        let jobs = job.map(|job| [raw(&job.0)]);
        let mut attributes = Attributes::new(if jobs.is_some() { 2 } else { 1 })?;
        if let Some(jobs) = &jobs {
            attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs)?;
        }
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &self.inherited)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = u32::try_from(std::mem::size_of::<STARTUPINFOEXW>()).map_err(io::Error::other)?;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        let [stdin, stdout, stderr] = self.inherited;
        startup.StartupInfo.hStdInput = stdin;
        startup.StartupInfo.hStdOutput = stdout;
        startup.StartupInfo.hStdError = stderr;
        startup.lpAttributeList = attributes.list();
        // The call may write to the command line: its own copy.
        let mut line = self.line.clone();
        let mut info = PROCESS_INFORMATION::default();
        let cwd = self.cwd.as_ref().map_or_else(PCWSTR::null, |d| PCWSTR(d.as_ptr()));
        #[expect(unsafe_code, reason = "CreateProcessW: the call that creates the tool")]
        // SAFETY: every pointer is to a buffer alive for the call (`application`, `line`, which the
        // call may write to, `environment`, `cwd`, `startup` and its attribute list, which `jobs`
        // and `inherited` back); the handles in them are open, owned by the job and the caller's
        // ends. On success `info` holds two handles the call opened for this process, which the
        // caller owns.
        let created = unsafe {
            CreateProcessW(
                PCWSTR(self.application.as_ptr()),
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                true,
                flags,
                Some(self.environment.as_ptr().cast::<c_void>()),
                cwd,
                &raw const startup.StartupInfo,
                &raw mut info,
            )
        };
        created?;
        Ok(info)
    }
}

/// Whether a process has `pid` and hasn't exited. `OpenProcess` refuses a pid no process has
/// (`ERROR_INVALID_PARAMETER`); any other refusal (another account's process: access denied) is a
/// process that runs, and so is one whose exit code can't be read.
pub(crate) fn process_runs(pid: u32) -> bool {
    #[expect(unsafe_code, reason = "OpenProcess for a query-only handle, owned from here on")]
    // SAFETY: no pointer is passed; the handle it returns is this process's alone.
    let opened = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
    let handle = match opened {
        Ok(h) => own(h),
        Err(e) => return e.code() != ERROR_INVALID_PARAMETER.to_hresult(),
    };
    let mut code = 0u32;
    #[expect(unsafe_code, reason = "GetExitCodeProcess on a process handle owned here")]
    // SAFETY: `handle` is open and owned here; `code` is writable.
    let read = unsafe { GetExitCodeProcess(raw(&handle), &raw mut code) };
    read.is_err() || u32::try_from(STILL_ACTIVE.0).is_ok_and(|active| active == code)
}

/// The raw handle of `h`, for a Win32 structure.
fn raw(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

/// Takes ownership of `h`, a handle a Win32 call just opened for this process.
fn own(h: HANDLE) -> OwnedHandle {
    #[expect(unsafe_code, reason = "a handle CreateProcessW, CreateJobObjectW or OpenProcess opened, owned from here on")]
    // SAFETY: `h` was just opened for this process by the call that returned it, and nothing else
    // owns or closes it.
    unsafe {
        OwnedHandle::from_raw_handle(h.0)
    }
}

/// Lets a process created with handle inheritance inherit `h`.
fn inheritable(h: &OwnedHandle) -> io::Result<()> {
    #[expect(unsafe_code, reason = "SetHandleInformation on a handle owned here")]
    // SAFETY: `h` is an open handle this process owns; only its inherit flag changes.
    let set = unsafe { SetHandleInformation(raw(h), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) };
    set.map_err(io::Error::from)
}

/// A process attribute list (`STARTUPINFOEXW`'s), deleted when dropped.
struct Attributes {
    /// Its buffer, of the size Windows asked for (`usize`s, for the alignment it needs).
    buffer: Vec<usize>,
}

impl Attributes {
    /// A list room for `count` attributes.
    fn new(count: u32) -> io::Result<Attributes> {
        let mut size = 0usize;
        #[expect(unsafe_code, reason = "InitializeProcThreadAttributeList, sizing call")]
        // SAFETY: the sizing call: no list, only `size` written. It "fails" with the size needed.
        let _sized = unsafe { InitializeProcThreadAttributeList(None, count, None, &raw mut size) };
        let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        #[expect(unsafe_code, reason = "InitializeProcThreadAttributeList on a buffer owned here")]
        // SAFETY: `buffer` is at least `size` bytes, aligned for a pointer, and lives as long as
        // the list (it is the list's).
        let made = unsafe { InitializeProcThreadAttributeList(Some(LPPROC_THREAD_ATTRIBUTE_LIST(buffer.as_mut_ptr().cast())), count, None, &raw mut size) };
        made?;
        Ok(Attributes { buffer })
    }

    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.buffer.as_mut_ptr().cast())
    }

    /// Sets `attribute` to the handles `value`, which must outlive the list's use.
    fn set(&mut self, attribute: u32, value: &[HANDLE]) -> io::Result<()> {
        let list = self.list();
        let attribute = usize::try_from(attribute).map_err(io::Error::other)?;
        #[expect(unsafe_code, reason = "UpdateProcThreadAttribute on the list owned here")]
        // SAFETY: `list` was initialized by `new`; `value` points to `value.len()` handles, which
        // the caller keeps alive until the process is created.
        let set = unsafe { UpdateProcThreadAttribute(list, 0, attribute, Some(value.as_ptr().cast()), std::mem::size_of_val(value), None, None) };
        set.map_err(io::Error::from)
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        let list = self.list();
        #[expect(unsafe_code, reason = "DeleteProcThreadAttributeList on the list owned here")]
        // SAFETY: `list` was initialized by `new` and is deleted once, its buffer still alive.
        unsafe {
            DeleteProcThreadAttributeList(list);
        }
    }
}

/// A job object, ending every process in it when its last handle closes until released.
#[derive(Debug)]
struct Job(OwnedHandle);

impl Job {
    fn new() -> io::Result<Job> {
        #[expect(unsafe_code, reason = "CreateJobObjectW: a new, unnamed job")]
        // SAFETY: no attributes, no name: a plain call that returns a new handle or an error.
        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }?;
        let job = Job(own(job));
        job.kill_on_close(true)?;
        Ok(job)
    }

    /// Sets or clears `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    fn kill_on_close(&self, on: bool) -> io::Result<()> {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if on {
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        let size = u32::try_from(std::mem::size_of_val(&info)).map_err(io::Error::other)?;
        #[expect(unsafe_code, reason = "SetInformationJobObject on the job owned here")]
        // SAFETY: `info` is a whole JOBOBJECT_EXTENDED_LIMIT_INFORMATION of `size` bytes, read
        // during the call only; the job handle is open.
        let set = unsafe { SetInformationJobObject(raw(&self.0), JobObjectExtendedLimitInformation, (&raw const info).cast(), size) };
        set.map_err(io::Error::from)
    }

    /// Puts `process`, created suspended outside any job, in the job.
    fn assign(&self, process: &OwnedHandle) -> io::Result<()> {
        #[expect(unsafe_code, reason = "AssignProcessToJobObject on the job and a process owned here")]
        // SAFETY: both handles are open and owned here.
        let assigned = unsafe { AssignProcessToJobObject(raw(&self.0), raw(process)) };
        assigned.map_err(io::Error::from)
    }

    /// Ends every process in the job.
    fn terminate(&self) -> io::Result<()> {
        #[expect(unsafe_code, reason = "TerminateJobObject on the job owned here")]
        // SAFETY: the job handle is open.
        let ended = unsafe { TerminateJobObject(raw(&self.0), 1) };
        ended.map_err(io::Error::from)
    }
}

/// A tool started in its job, waited for on its process handle.
#[derive(Debug)]
struct JobChild {
    pid: u32,
    process: Arc<OwnedHandle>,
    job: Job,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    /// The one thread that waits for its exit, once asked for: kept when a `wait` is dropped (a
    /// `select!` drops it at each line read), since the thread itself can't be called off.
    waiting: Option<JoinHandle<io::Result<Option<ExitStatus>>>>,
    /// How it exited, once seen.
    exited: Option<ExitStatus>,
}

/// Waits `ms` milliseconds at most for `process` to exit: how it exited, or none yet.
fn wait_for(process: &OwnedHandle, ms: u32) -> io::Result<Option<ExitStatus>> {
    #[expect(unsafe_code, reason = "WaitForSingleObject on a process handle owned here")]
    // SAFETY: the process handle is open for the call.
    let waited = unsafe { WaitForSingleObject(raw(process), ms) };
    if waited == WAIT_TIMEOUT {
        return Ok(None);
    }
    if waited != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 0u32;
    #[expect(unsafe_code, reason = "GetExitCodeProcess on a process handle owned here")]
    // SAFETY: the process handle is open; `code` is writable.
    let read = unsafe { GetExitCodeProcess(raw(process), &raw mut code) };
    read?;
    Ok(Some(ExitStatus::from_raw(code)))
}

impl ChildWrapper for JobChild {
    fn inner(&self) -> &dyn ChildWrapper {
        self
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self
    }

    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        self
    }

    fn process_handle(&self) -> Option<BorrowedHandle<'_>> {
        Some(self.process.as_handle())
    }

    fn stdin(&mut self) -> &mut Option<ChildStdin> {
        &mut self.stdin
    }

    fn stdout(&mut self) -> &mut Option<ChildStdout> {
        &mut self.stdout
    }

    fn stderr(&mut self) -> &mut Option<ChildStderr> {
        &mut self.stderr
    }

    fn id(&self) -> Option<u32> {
        self.exited.is_none().then_some(self.pid)
    }

    fn start_kill(&mut self) -> io::Result<()> {
        self.job.terminate()
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.exited.is_none() {
            self.exited = wait_for(&self.process, 0)?;
        }
        Ok(self.exited)
    }

    fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
        Box::pin(async move {
            if let Some(status) = self.exited {
                return Ok(status);
            }
            let process = &self.process;
            let waiting = self.waiting.get_or_insert_with(|| {
                let process = Arc::clone(process);
                tokio::task::spawn_blocking(move || wait_for(&process, INFINITE))
            });
            let waited = waiting.await;
            // It answered: awaited again, it would panic.
            self.waiting = None;
            let status = waited.map_err(io::Error::other)??;
            let status = status.ok_or_else(|| io::Error::other("the tool's wait returned before it exited"))?;
            self.exited = Some(status);
            Ok(status)
        })
    }
}

impl Drop for JobChild {
    /// A tool that exited on its own: what it left running is its business, so the job no longer
    /// ends it on close. One still running (cut short, or this process exiting) ends with its tree.
    fn drop(&mut self) {
        if self.exited.is_some()
            && let Err(e) = self.job.kill_on_close(false)
        {
            tracing::debug!(pid = self.pid, error = %e, "a tool's job couldn't be released: what it left running ends with it");
        }
    }
}
