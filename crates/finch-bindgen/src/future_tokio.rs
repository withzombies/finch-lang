// One context per imported Rust package, initialized on first use. Finch
// polls the outer future. Tokio supplies drivers and runs Tokio children.
pub(super) fn enter() -> tokio::runtime::EnterGuard<'static> {
    static DRIVER: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    DRIVER
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("finch-tokio")
                .enable_all()
                .build()
                .unwrap_or_else(|err| {
                    eprintln!("Finch could not initialize the requested Tokio driver: {err}");
                    std::process::abort()
                })
        })
        .enter()
}
