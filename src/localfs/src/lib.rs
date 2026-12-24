pub mod drives_root_rpc;
pub mod local_rpc;
pub mod utils;

pub fn set_connect_timeout_secs(secs: u64) {
    common::set_connect_timeout_secs(secs);
}

pub fn set_request_timeout_secs(secs: u64) {
    common::set_request_timeout_secs(secs);
}

pub fn hostname() -> String {
    static HOSTNAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            #[cfg(feature = "gtk")]
            let h = gtk::glib::host_name().to_string();
            #[cfg(not(feature = "gtk"))]
            let h = std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| std::env::var("HOSTNAME").ok())
                .unwrap_or_default();
            if h.is_empty() {
                "Computer".to_string()
            } else {
                h
            }
        })
        .clone()
}
