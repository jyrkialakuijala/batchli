//! The settings file: `key=value` lines. A missing file means values that suit the computer.

use batchli_core::schedule::Config;
use batchli_core::units::{parse_bytes, parse_seconds};

/// Apply a settings file to the default values.
pub fn read(text: &str, mut config: Config) -> Result<Config, String> {
    for (i, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        set(&mut config, line).map_err(|e| format!("line {}: {e}", i + 1))?;
    }
    let sum: f64 = config.shares.iter().map(|s| s.1).sum();
    if sum > 100.0 {
        return Err(format!("the shares add up to {sum}, more than 100"));
    }
    if config.pool_memory == 0 || config.pool_cpus == 0 {
        return Err("the pool is empty".into());
    }
    config.least_free_memory = config.least_free_memory.min(config.reserve_memory);
    config.danger_memory = config.danger_memory.min(config.least_free_memory / 2);
    config.first_memory = config.first_memory.min(config.pool_memory);
    config.other_job_memory = config.other_job_memory.min(config.pool_memory);
    Ok(config)
}

fn set(config: &mut Config, line: &str) -> Result<(), String> {
    let (key, value) = line.split_once('=').ok_or("not key=value")?;
    let (key, value) = (key.trim(), value.trim());
    let whole = || value.parse::<u32>().map_err(|_| format!("{key}={value} is not a whole number"));
    match key {
        "pool_memory" => config.pool_memory = parse_bytes(value)?,
        "pool_cpus" => config.pool_cpus = whole()?,
        "gpus" => config.gpus = whole()?,
        "tentative" => config.tentative = whole()? != 0,
        "raise_caps" => config.raise_caps = whole()? != 0,
        "reserve_memory" => config.reserve_memory = parse_bytes(value)?,
        "least_free_memory" => config.least_free_memory = parse_bytes(value)?,
        "reserve_disk" => {
            config.reserve_disk = parse_bytes(value)?;
            config.danger_disk = config.reserve_disk / 4;
        }
        "ai_server" => {
            let server = value.strip_prefix("http://").unwrap_or(value).trim_end_matches('/');
            if server.contains('/') || !server.contains(':') {
                return Err("write ai_server=http://HOST:PORT".into());
            }
            config.ai_server = server.to_string();
        }
        "ai_listen" => {
            // Whoever reaches this address can use the model as far as its key allows.
            let address: std::net::SocketAddr = value.parse().map_err(|_| "write ai_listen=127.0.0.1:PORT")?;
            if !address.ip().is_loopback() {
                return Err("ai_listen must be an address of this computer only, such as 127.0.0.1:9931".into());
            }
            config.ai_listen = value.to_string();
        }
        "ai_queries" => config.ai_queries = whole()?,
        "ai_context" => config.ai_context = u64::from(whole()?),
        "log_limit" => config.log_limit = parse_bytes(value)?.max(1 << 20),
        "keep_failed_output" => config.keep_failed_output = parse_seconds(value)?,
        "keep_logs" => config.keep_logs = parse_seconds(value)?,
        "first_memory" => config.first_memory = parse_bytes(value)?,
        "other_job_memory" => config.other_job_memory = parse_bytes(value)?,
        "share" => {
            let (share, folder) = value.split_once(' ').ok_or("write share=90 /path/of/the/project")?;
            let share: f64 = share.parse().map_err(|_| format!("{share:?} is not a share"))?;
            let folder = folder.trim().trim_end_matches('/');
            if !(share > 0.0 && share <= 100.0) || !folder.starts_with('/') {
                return Err("write share=90 /path/of/the/project, with a share of up to 100".into());
            }
            config.shares.push((folder.to_string(), share));
        }
        _ => return Err(format!("there is no setting {key:?}")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        Config::for_computer(100 << 30, 32, 1)
    }

    #[test]
    fn an_empty_file_changes_nothing() {
        let c = read("\n# only a comment\n", base()).unwrap();
        assert_eq!(format!("{c:?}"), format!("{:?}", base()));
    }

    #[test]
    fn settings_are_read() {
        let text = "pool_memory = 50G  # half\npool_cpus=20\nshare=80 /a/b/\nshare=5.5 /c d\ngpus=0\ntentative=0\nraise_caps=0\nreserve_disk=1G\nlog_limit=2M\nkeep_logs=2d\nkeep_failed_output=90\nai_server=http://box:80/\nai_queries=8\nai_context=131072\nai_listen=127.0.0.1:81";
        let c = read(text, base()).unwrap();
        assert_eq!((c.pool_memory, c.pool_cpus, c.gpus, c.reserve_disk), (50 << 30, 20, 0, 1 << 30));
        assert!(base().tentative && !c.tentative && base().raise_caps && !c.raise_caps);
        assert_eq!((c.danger_disk, c.log_limit), (1 << 28, 2 << 20));
        assert_eq!((c.keep_logs, c.keep_failed_output), (172_800.0, 90.0));
        assert_eq!((c.ai_server.as_str(), c.ai_listen.as_str(), c.ai_queries, c.ai_context), ("box:80", "127.0.0.1:81", 8, 131_072));
        assert_eq!(c.shares, [("/a/b".to_string(), 80.0), ("/c d".to_string(), 5.5)]);
    }

    #[test]
    fn mistakes_are_told_with_their_line() {
        for (text, part) in [
            ("\nnonsense", "line 2"),
            ("pool_memroy=1G", "pool_memroy"),
            ("pool_cpus=x", "whole number"),
            ("share=90", "/path"),
            ("share=0 /a", "share"),
            ("share=90 relative", "/path"),
            ("share=60 /a\nshare=50 /b", "110"),
            ("ai_server=https://box:80", "http://"),
            ("ai_listen=0.0.0.0:80", "this computer only"),
            ("pool_cpus=0", "empty"),
            ("pool_memory=much", "size"),
        ] {
            let e = read(text, base()).unwrap_err();
            assert!(e.contains(part), "{text:?}: {e}");
        }
    }

    #[test]
    fn dependent_limits_stay_consistent() {
        let c = read("pool_memory=2G\nreserve_memory=1G", base()).unwrap();
        assert!(c.first_memory <= c.pool_memory && c.other_job_memory <= c.pool_memory && c.danger_memory < c.reserve_memory);
        let c = read("least_free_memory=6G\nreserve_memory=25G", base()).unwrap();
        assert_eq!((c.least_free_memory, c.danger_memory, c.reserve_memory), (6 << 30, 3 << 30, 25 << 30));
    }
}
