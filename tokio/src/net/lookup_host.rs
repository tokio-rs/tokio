cfg_net! {
    use crate::net::addr::{self, ToSocketAddrs};

    use std::io;
    use std::net::SocketAddr;

    /// Performs a DNS resolution.
    ///
    /// The returned iterator may not actually yield any values depending on the
    /// outcome of any resolution performed.
    ///
    /// This API is not intended to cover all DNS use cases. Anything beyond the
    /// basic use case should be done with a specialized library.
    ///
    /// # Cancellation
    ///
    /// Currently, when `host` needs to be resolved, the lookup is performed as an
    /// ordinary blocking call to the operating system on a thread from Tokio's
    /// [blocking thread pool], and it is impossible to cancel the lookup once it
    /// has been started. Dropping the returned future (for example, because a
    /// timeout elapsed) stops waiting for the result, but the lookup keeps
    /// running until it completes. Runtime shutdown waits for such lookups to
    /// finish, so a slow DNS server can delay shutdown.
    ///
    /// This is an implementation detail and may change in the future, for
    /// example on platforms that provide a non-blocking way to do DNS lookups.
    ///
    /// The same applies to other Tokio functions that accept a host name, such
    /// as [`TcpStream::connect`], since they resolve it in the same way.
    ///
    /// [blocking thread pool]: fn@crate::task::spawn_blocking
    /// [`TcpStream::connect`]: crate::net::TcpStream::connect
    ///
    /// # Examples
    ///
    /// To resolve a DNS entry:
    ///
    /// ```no_run
    /// use tokio::net;
    /// use std::io;
    ///
    /// #[tokio::main]
    /// async fn main() -> io::Result<()> {
    ///     for addr in net::lookup_host("localhost:3000").await? {
    ///         println!("socket address is {}", addr);
    ///     }
    ///
    ///     Ok(())
    /// }
    /// ```
    pub async fn lookup_host<T>(host: T) -> io::Result<impl Iterator<Item = SocketAddr>>
    where
        T: ToSocketAddrs
    {
        addr::to_socket_addrs(host).await
    }
}
