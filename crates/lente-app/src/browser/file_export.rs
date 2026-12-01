use std::{
    fs::File,
    future::Future,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use gpui_kit::App;

pub(super) fn pick_new<F, T>(
    cx: &App,
    file_name: &str,
    save: F,
) -> impl Future<Output = Option<Result<T, &'static str>>> + use<F, T>
where
    F: FnOnce(&Path) -> io::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let directory = std::env::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let selection = cx.prompt_for_new_path(&directory, Some(file_name));
    let executor = cx.background_executor().clone();
    async move {
        match selection.await {
            Ok(Ok(None)) => None,
            Ok(Ok(Some(path))) => Some(executor.spawn(async move { save(&path) }).await.map_err(
                |error| match error.kind() {
                    ErrorKind::AlreadyExists => {
                        "A file already exists at that location. Choose a new file name."
                    }
                    ErrorKind::PermissionDenied => {
                        "Permission to save in that location was denied."
                    }
                    _ => "Could not write the file. Choose a writable location and try again.",
                },
            )),
            _ => Some(Err("The native save picker was unavailable. Try again.")),
        }
    }
}

pub(super) fn save_new(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    write(file.as_file_mut())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path).map_err(|error| error.error)?;
    Ok(())
}
