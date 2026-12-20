use std::io;
use std::os::fd::AsFd;
use std::path::Path;

use crate::fs::asyncify;

/// Change the owner and group of the specified path.
///
/// This is an async version of [`std::os::unix::fs::chown`].
pub async fn chown(path: impl AsRef<Path>, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
    let path = path.as_ref().to_owned();
    asyncify(move || std::os::unix::fs::chown(path, uid, gid)).await
}
/// Change the owner and group of the specified path, without dereferencing symbolic links.
///
/// This is an async version of [`std::os::unix::fs::lchown`].
pub async fn lchown(path: impl AsRef<Path>, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
    let path = path.as_ref().to_owned();
    asyncify(move || std::os::unix::fs::lchown(path, uid, gid)).await
}

/// Change the owner and group of the file referenced by the specified open file descriptor.
///
/// This is an async version of [`std::os::unix::fs::fchown`].
///
/// If `f` is not `Send + 'static`, you can try some variation of `f.as_fd().try_clone_to_owned()`,
/// but bear in mind that this may fail, and will prevent `f` from properly closing until `fchown` completes.
pub async fn fchown(
    f: impl AsFd + Send + 'static,
    uid: Option<u32>,
    gid: Option<u32>,
) -> io::Result<()> {
    asyncify(move || std::os::unix::fs::fchown(f, uid, gid)).await
}
