use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use workbench_relay::{
    RelayConfig, RelayError, RelayServer, RelayTlsMode, default_burst_bytes,
    load_server_config_from_pem_files,
};

struct CliArgs {
    listen: SocketAddr,
    relay_host: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    allow_plaintext_ws_for_test: bool,
    max_global_conns: usize,
    max_tunnels_per_slot: usize,
    max_frame_bytes: usize,
    backpressure_queue_depth: usize,
    rate_limit_bytes_per_sec: u64,
    rate_limit_burst_bytes: Option<u64>,
    idle_timeout_secs: u64,
    register_timeout_secs: u64,
    tunnel_attach_timeout_secs: u64,
    heartbeat_interval_secs: u64,
    ready_file: Option<PathBuf>,
    show_help: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([0, 0, 0, 0], 443)),
            relay_host: None,
            tls_cert: None,
            tls_key: None,
            allow_plaintext_ws_for_test: false,
            max_global_conns: RelayConfig::DEFAULT_MAX_GLOBAL_CONNS,
            max_tunnels_per_slot: RelayConfig::DEFAULT_MAX_TUNNELS_PER_SLOT,
            max_frame_bytes: RelayConfig::DEFAULT_MAX_FRAME_BYTES,
            backpressure_queue_depth: RelayConfig::DEFAULT_BACKPRESSURE_QUEUE_DEPTH,
            rate_limit_bytes_per_sec: RelayConfig::DEFAULT_RATE_LIMIT_BYTES_PER_SEC,
            rate_limit_burst_bytes: None,
            idle_timeout_secs: RelayConfig::DEFAULT_IDLE_TIMEOUT_SECS,
            register_timeout_secs: RelayConfig::DEFAULT_REGISTER_TIMEOUT_SECS,
            tunnel_attach_timeout_secs: RelayConfig::DEFAULT_TUNNEL_ATTACH_TIMEOUT_SECS,
            heartbeat_interval_secs: RelayConfig::DEFAULT_HEARTBEAT_INTERVAL_SECS,
            ready_file: None,
            show_help: false,
        }
    }
}

fn usage_text() -> &'static str {
    "\
workbench-relay - minimal cross-platform opaque WSS relay server

USAGE:
    workbench-relay [OPTIONS]

OPTIONS:
    --listen <ADDR>                     Bind address (default: 0.0.0.0:443)
    --relay-host <HOSTNAME>             Canonical relay hostname bound into Ed25519 signatures
    --tls-cert <PEM_PATH>               Server TLS certificate chain (PEM) for WSS
    --tls-key <PEM_PATH>                Server TLS private key (PEM) for WSS
    --allow-plaintext-ws-for-test       Allow plaintext WS without TLS (local testing only)
    --max-global-conns <N>              Global concurrent WebSocket connection limit (default: 1024)
    --max-tunnels-per-slot <N>          Max concurrent tunnels per registered slot (default: 32)
    --max-frame-bytes <N>               Max binary frame size in bytes (default: 262144)
    --backpressure-queue-depth <N>      Bounded per-direction frame queue depth (default: 16)
    --rate-limit-bytes-per-sec <N>      Per-slot bandwidth cap in bytes/sec, 0=unlimited (default: 10485760)
    --rate-limit-burst-bytes <N>        Token bucket burst bytes (default: auto)
    --idle-timeout-secs <N>             Idle timeout in seconds for slots/tunnels (default: 120)
    --register-timeout-secs <N>         Ed25519 challenge-response timeout in seconds (default: 10)
    --tunnel-attach-timeout-secs <N>    Host tunnel attach timeout in seconds (default: 10)
    --heartbeat-interval-secs <N>       Control WebSocket ping interval in seconds (default: 25)
    --ready-file <PATH>                 Write bound socket address once listening
    -h, --help                          Show this help message"
}

fn parse_args<I>(iter: I) -> Result<CliArgs, RelayError>
where
    I: IntoIterator<Item = String>,
{
    let mut args = CliArgs::default();
    let mut it = iter.into_iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => {
                args.show_help = true;
                return Ok(args);
            }
            "--allow-plaintext-ws-for-test" => args.allow_plaintext_ws_for_test = true,
            "--listen" => {
                let val = next_val(&mut it, "--listen")?;
                args.listen = val
                    .parse()
                    .map_err(|err| RelayError::Config(format!("invalid --listen '{val}': {err}")))?;
            }
            "--relay-host" => args.relay_host = Some(next_val(&mut it, "--relay-host")?),
            "--tls-cert" => args.tls_cert = Some(PathBuf::from(next_val(&mut it, "--tls-cert")?)),
            "--tls-key" => args.tls_key = Some(PathBuf::from(next_val(&mut it, "--tls-key")?)),
            "--ready-file" => {
                args.ready_file = Some(PathBuf::from(next_val(&mut it, "--ready-file")?))
            }
            "--max-global-conns" => {
                args.max_global_conns = parse_num(&mut it, "--max-global-conns")?;
            }
            "--max-tunnels-per-slot" => {
                args.max_tunnels_per_slot = parse_num(&mut it, "--max-tunnels-per-slot")?;
            }
            "--max-frame-bytes" => {
                args.max_frame_bytes = parse_num(&mut it, "--max-frame-bytes")?;
            }
            "--backpressure-queue-depth" => {
                args.backpressure_queue_depth = parse_num(&mut it, "--backpressure-queue-depth")?;
            }
            "--rate-limit-bytes-per-sec" => {
                args.rate_limit_bytes_per_sec = parse_num(&mut it, "--rate-limit-bytes-per-sec")?;
            }
            "--rate-limit-burst-bytes" => {
                args.rate_limit_burst_bytes = Some(parse_num(&mut it, "--rate-limit-burst-bytes")?);
            }
            "--idle-timeout-secs" => {
                args.idle_timeout_secs = parse_num(&mut it, "--idle-timeout-secs")?;
            }
            "--register-timeout-secs" => {
                args.register_timeout_secs = parse_num(&mut it, "--register-timeout-secs")?;
            }
            "--tunnel-attach-timeout-secs" => {
                args.tunnel_attach_timeout_secs =
                    parse_num(&mut it, "--tunnel-attach-timeout-secs")?;
            }
            "--heartbeat-interval-secs" => {
                args.heartbeat_interval_secs = parse_num(&mut it, "--heartbeat-interval-secs")?;
            }
            other => {
                return Err(RelayError::Config(format!(
                    "unknown argument '{other}' (use --help for usage)"
                )));
            }
        }
    }
    Ok(args)
}

fn next_val<I>(it: &mut I, flag: &str) -> Result<String, RelayError>
where
    I: Iterator<Item = String>,
{
    it.next()
        .ok_or_else(|| RelayError::Config(format!("missing value for {flag}")))
}

fn parse_num<T, I>(it: &mut I, flag: &str) -> Result<T, RelayError>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
    I: Iterator<Item = String>,
{
    let raw = next_val(it, flag)?;
    raw.parse::<T>()
        .map_err(|err| RelayError::Config(format!("invalid {flag} '{raw}': {err}")))
}

fn build_config(args: CliArgs) -> Result<RelayConfig, RelayError> {
    let tls = match (args.tls_cert, args.tls_key, args.allow_plaintext_ws_for_test) {
        (Some(cert), Some(key), false) => {
            RelayTlsMode::Rustls(load_server_config_from_pem_files(&cert, &key)?)
        }
        (None, None, true) => RelayTlsMode::PlaintextForTest,
        (Some(_), Some(_), true) => {
            return Err(RelayError::Config(
                "cannot combine --tls-cert/--tls-key with --allow-plaintext-ws-for-test".into(),
            ));
        }
        (Some(_), None, _) | (None, Some(_), _) => {
            return Err(RelayError::Config(
                "both --tls-cert and --tls-key must be provided together".into(),
            ));
        }
        (None, None, false) => {
            return Err(RelayError::Config(
                "TLS is required: provide --tls-cert and --tls-key (or --allow-plaintext-ws-for-test for local tests)".into(),
            ));
        }
    };

    let relay_host = match args.relay_host {
        Some(h) => h,
        None if matches!(tls, RelayTlsMode::PlaintextForTest) => "localhost".to_string(),
        None => {
            return Err(RelayError::Config(
                "--relay-host <hostname> is required when running with TLS".into(),
            ));
        }
    };

    let mut cfg = RelayConfig::new(args.listen, relay_host, tls);
    cfg.max_global_conns = args.max_global_conns;
    cfg.max_tunnels_per_slot = args.max_tunnels_per_slot;
    cfg.max_frame_bytes = args.max_frame_bytes;
    cfg.backpressure_queue_depth = args.backpressure_queue_depth;
    cfg.rate_limit_bytes_per_sec = args.rate_limit_bytes_per_sec;
    cfg.rate_limit_burst_bytes = args
        .rate_limit_burst_bytes
        .unwrap_or_else(|| default_burst_bytes(args.rate_limit_bytes_per_sec, args.max_frame_bytes));
    cfg.idle_timeout = Duration::from_secs(args.idle_timeout_secs);
    cfg.register_timeout = Duration::from_secs(args.register_timeout_secs);
    cfg.tunnel_attach_timeout = Duration::from_secs(args.tunnel_attach_timeout_secs);
    cfg.heartbeat_interval = Duration::from_secs(args.heartbeat_interval_secs);
    cfg.ready_file = args.ready_file;
    cfg.validate()?;
    Ok(cfg)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };
    if args.show_help {
        println!("{}", usage_text());
        return ExitCode::SUCCESS;
    }

    let config = match build_config(args) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let mode_label = match config.tls {
        RelayTlsMode::Rustls(_) => "wss",
        RelayTlsMode::PlaintextForTest => "ws-plaintext-test",
    };

    let handle = match RelayServer::spawn(config).await {
        Ok(h) => h,
        Err(err) => {
            eprintln!("error: failed to start workbench-relay: {err}");
            return ExitCode::FAILURE;
        }
    };

    eprintln!(
        "workbench-relay listening on {} (mode={}, relay_host={})",
        handle.local_addr(),
        mode_label,
        handle.relay_host()
    );

    if let Err(err) = tokio::signal::ctrl_c().await {
        eprintln!("warning: ctrl_c handler error: {err}");
    }
    handle.shutdown().await;
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_requires_tls_unless_plaintext_test_flag_is_explicit() {
        let args = parse_args(vec!["--listen".into(), "127.0.0.1:0".into()]).unwrap();
        assert!(build_config(args).is_err());

        let args = parse_args(vec![
            "--listen".into(),
            "127.0.0.1:0".into(),
            "--relay-host".into(),
            "relay.local".into(),
            "--allow-plaintext-ws-for-test".into(),
            "--max-global-conns".into(),
            "128".into(),
            "--max-tunnels-per-slot".into(),
            "8".into(),
            "--rate-limit-bytes-per-sec".into(),
            "524288".into(),
            "--idle-timeout-secs".into(),
            "30".into(),
        ])
        .unwrap();
        let cfg = build_config(args).unwrap();
        assert_eq!(cfg.relay_host, "relay.local");
        assert_eq!(cfg.max_global_conns, 128);
        assert_eq!(cfg.max_tunnels_per_slot, 8);
        assert_eq!(cfg.rate_limit_bytes_per_sec, 524_288);
        assert_eq!(cfg.idle_timeout, Duration::from_secs(30));
    }
}
