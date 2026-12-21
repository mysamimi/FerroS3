use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
pub struct BucketConfig {
    pub name: String,
    pub storage: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct AuthConfig {
    pub access_key: String,
    pub secret_key: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub port: u16,
    pub endpoint: String,
    pub verbose: bool,
    #[serde(default = "default_cache_size")]
    pub cache_size: usize,
    /// Seconds a cached HEAD result stays valid before the file is re-statted (default
    /// 30; 0 disables the stat cache). Bounds how stale a HEAD can be after the file is
    /// changed outside FerroS3. Writes and deletes through FerroS3 invalidate immediately.
    #[serde(default = "default_stat_cache_ttl_secs")]
    pub stat_cache_ttl_secs: u64,
    /// Fsync each uploaded object before acknowledging the PUT (default true). Set to
    /// false to trade crash durability for PUT latency, e.g. when the proxy fronts a
    /// cache or replica rather than the source of truth.
    #[serde(default = "default_fsync")]
    pub fsync: bool,
    /// Give up on a request that hasn't produced a response within this many seconds
    /// (0 disables). It bounds handler work — the ListObjects walk, the stat calls —
    /// so a hung storage mount fails the request instead of holding the connection
    /// open forever. Requests that carry a body (PUT/POST) are exempt: their duration
    /// is the client's upload speed, not the server's, and so is streaming a response
    /// body, which the timeout also does not cover.
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// After a DELETE empties a directory, remove it and every empty directory above it
    /// (default true). S3 has no folders, so clients delete a "directory" by deleting
    /// each key under it — without this the emptied directory tree stays on disk forever.
    /// Only ever removes directories that hold nothing. Set to false when something
    /// outside FerroS3 depends on those directories continuing to exist.
    #[serde(default = "default_prune_empty_dirs")]
    pub prune_empty_dirs: bool,
    pub auth: Option<AuthConfig>,
    pub buckets: Vec<BucketConfig>,
    /// `GET /health/ready` access policy. Optional; the defaults serve everyone the
    /// cached result.
    #[serde(default)]
    pub health: HealthConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct HealthConfig {
    /// Networks (`10.0.0.0/8`, `fd00::/8`) or addresses whose probes always get a live
    /// storage check. Put the orchestrator and monitoring here.
    #[serde(default)]
    pub allowlist: Vec<String>,
    /// Proxies or load balancers whose `X-Forwarded-For` header is believed. Leave
    /// empty when clients connect directly; any other peer's header is ignored, so it
    /// can't be used to claim an allowlisted address.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
    /// How long a probe result is served to callers outside the allowlist before it is
    /// rechecked (default 600).
    #[serde(default = "default_health_cache_ttl_secs")]
    pub cache_ttl_secs: u64,
}

impl Default for HealthConfig {
    fn default() -> Self {
        HealthConfig {
            allowlist: Vec::new(),
            trusted_proxies: Vec::new(),
            cache_ttl_secs: default_health_cache_ttl_secs(),
        }
    }
}

fn default_health_cache_ttl_secs() -> u64 {
    600
}

fn default_cache_size() -> usize {
    10000
}

fn default_stat_cache_ttl_secs() -> u64 {
    30
}

fn default_fsync() -> bool {
    true
}

fn default_request_timeout_secs() -> u64 {
    30
}

fn default_prune_empty_dirs() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fsync_defaults_to_true_for_existing_configs() {
        // A config written before the `fsync` option existed must keep durable PUTs.
        let yaml = "port: 8080\nendpoint: \"0.0.0.0\"\nverbose: false\nbuckets: []\n";
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(config.fsync);
        assert_eq!(config.cache_size, 10000);
        assert_eq!(config.stat_cache_ttl_secs, 30);
        assert_eq!(config.request_timeout_secs, 30);
        assert!(config.prune_empty_dirs);
    }
}
