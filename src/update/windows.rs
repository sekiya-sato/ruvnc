use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
    System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};

const DIRECTORY: &str = "RUVNC_UPDATE_STAGE";
const PASSWORD: &str = "RUVNC_RESTART_PASSWORD";
const EXE: &str = "ruvnc.exe";
const PREFIX: &str = "ruvnc-update-";
const START_TIMEOUT: Duration = Duration::from_secs(10);

struct Process(HANDLE);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub(super) fn stage(exe: &[u8], password: Option<&str>) -> io::Result<()> {
    let running = std::env::current_exe()?;
    if !running
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(EXE))
    {
        return Err(io::Error::other(
            "the installed server must be named ruvnc.exe",
        ));
    }
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let name = nonce.iter().fold(PREFIX.to_owned(), |mut result, byte| {
        use std::fmt::Write;
        write!(result, "{byte:02x}").unwrap();
        result
    });
    let directory = running.with_file_name(name);
    fs::create_dir(&directory)?;
    let mut helper = None;
    let staged = (|| {
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(directory.join("new.exe"))?;
        file.write_all(exe)?;
        file.sync_all()?;
        fs::copy(running, directory.join("helper.exe"))?;
        // Keep the original application arguments, working directory and inherited environment.
        let mut args = std::env::args_os().skip(1);
        let mut task = Command::new(directory.join("helper.exe"));
        task.arg("apply-update")
            .arg(std::process::id().to_string())
            .env_remove(DIRECTORY);
        let mode = args.next();
        match (password, mode.as_deref().and_then(OsStr::to_str)) {
            (Some(password), Some("server")) => {
                task.args(args).env(PASSWORD, password);
            }
            (Some(password), None) if mode.is_none() => {
                task.env(PASSWORD, password);
            }
            (Some(password), Some(flag)) if flag.starts_with("--") => {
                task.args(mode).args(args).env(PASSWORD, password);
            }
            (None, Some("run-service")) => {
                task.arg("--service-managed");
            }
            _ => return Err(io::Error::other("invalid mode for update")),
        }
        let child = task.spawn()?;
        helper = Some(child);
        wait_ready(&directory.join("armed"), helper.as_mut().unwrap())
    })();
    if staged.is_err() {
        if let Some(child) = &mut helper {
            stop(child);
        }
        clean(&directory);
    }
    staged
}

pub(super) fn apply(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let helper = std::env::current_exe()?;
    let directory = helper
        .parent()
        .filter(|path| {
            path.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| {
                    name.strip_prefix(PREFIX).is_some_and(|suffix| {
                        suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                })
        })
        .ok_or_else(|| io::Error::other("invalid update directory"))?;
    if helper.file_name() != Some(OsStr::new("helper.exe")) {
        return Err(io::Error::other("update must run from the temporary copy"));
    }
    let parent = args
        .next()
        .and_then(|value| value.to_str()?.parse::<u32>().ok())
        .ok_or_else(|| io::Error::other("invalid server process id"))?;
    let arguments: Vec<_> = args.collect();
    let running = directory.parent().unwrap().join(EXE);
    let backup = directory.join("old.exe");
    let ready = directory.join("ready");
    let parent = Process(
        unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, parent) }.map_err(io::Error::other)?,
    );
    fs::File::create_new(directory.join("armed"))?;
    if unsafe { WaitForSingleObject(parent.0, 30_000) } != WAIT_OBJECT_0 {
        return Err(io::Error::other("server did not stop; update canceled"));
    }
    drop(parent);
    if arguments
        .first()
        .is_some_and(|value| value == "--service-managed")
    {
        return apply_service(directory, &running, &backup, &ready);
    }
    if let Err(error) = move_image(&running, &backup) {
        crate::log_error!(
            "Server update could not move the executable; restarting previous version: {error}"
        );
        launch(&running, &arguments, directory)?;
        return Ok(());
    }
    let install = (|| {
        move_image(&directory.join("new.exe"), &running)?;
        let mut child = launch(&running, &arguments, directory)?;
        if let Err(error) = wait_ready(&ready, &mut child) {
            stop(&mut child);
            return Err(error);
        }
        Ok::<(), io::Error>(())
    })();
    if let Err(error) = install {
        crate::log_error!("Server update failed; restoring previous version: {error}");
        if running.exists() {
            fs::remove_file(&running)?;
        }
        move_image(&backup, &running)?;
        if ready.is_file() {
            fs::remove_file(&ready)?;
        }
        launch(&running, &arguments, directory)?;
        return Ok(());
    }
    fs::remove_file(&backup)?;
    Ok(())
}

fn apply_service(directory: &Path, running: &Path, backup: &Path, ready: &Path) -> io::Result<()> {
    let name = directory
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| io::Error::other("missing update directory"))?;
    if let Err(error) = move_image(running, backup) {
        crate::service::start(name)?;
        fs::write(directory.join("finalized"), b"restored")?;
        return Err(error);
    }
    let result = (|| {
        move_image(&directory.join("new.exe"), running)?;
        crate::service::start(name)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready.is_file() {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "service worker did not start",
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok::<(), io::Error>(())
    })();
    if let Err(error) = result {
        crate::service::stop()?;
        if running.exists() {
            move_image(running, &directory.join("new.exe"))?;
        }
        move_image(backup, running)?;
        if ready.is_file() {
            fs::remove_file(ready)?;
        }
        crate::service::start(name)?;
        fs::write(directory.join("finalized"), b"restored")?;
        return Err(error);
    }
    fs::remove_file(backup)?;
    fs::write(directory.join("finalized"), b"done")
}

fn move_image(source: &Path, destination: &Path) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match fs::rename(source, destination) {
            Err(error)
                if matches!(error.raw_os_error(), Some(5 | 32)) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

fn launch(exe: &Path, args: &[OsString], directory: &Path) -> io::Result<Child> {
    Command::new(exe)
        .arg("server")
        .args(args)
        .env(DIRECTORY, directory)
        .spawn()
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_ready(ready: &Path, child: &mut Child) -> io::Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if child.try_wait()?.is_some() {
            return Err(io::Error::other("process exited before it was ready"));
        }
        if ready.is_file() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "startup timed out"));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub(super) fn restart_password() -> Option<String> {
    std::env::var_os(DIRECTORY)?;
    std::env::var(PASSWORD).ok()
}

pub(super) fn mark_ready() -> io::Result<()> {
    if let Some(directory) = std::env::var_os(DIRECTORY).map(PathBuf::from) {
        let expected = std::env::current_exe()?;
        if directory.parent() != expected.parent()
            || !directory
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.starts_with(PREFIX))
            || !directory.join("armed").is_file()
        {
            return Err(io::Error::other("invalid update startup marker"));
        }
        fs::File::create_new(directory.join("ready"))?;
        thread::spawn(move || {
            // The helper validates the marker, then closes its own image before it can be removed.
            thread::sleep(Duration::from_secs(2));
            for name in ["helper.exe", "ready", "armed", "new.exe"] {
                let _ = fs::remove_file(directory.join(name));
            }
            let _ = fs::remove_dir(directory);
        });
    }
    Ok(())
}

fn clean(directory: &Path) {
    for name in ["helper.exe", "ready", "armed", "new.exe", "old.exe"] {
        let _ = fs::remove_file(directory.join(name));
    }
    let _ = fs::remove_dir(directory);
}
