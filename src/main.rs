use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use myformer::server::{Server, SslMode, Tls};
use myformer::{Config, Key, Log, import, transform};

/// A release's version, which its build is given (the Dockerfile's
/// MYFORMER_VERSION, set by CI from the tag it builds); any other build is dev.
const VERSION: &str = match option_env!("MYFORMER_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => "dev",
};

const ENVIRONMENT: &str = "\
Environment:
  MYFORMER_SECRET  Same secret, same replacements on every run; unset, new ones each run
  MYSQL_PWD        Server password (import)";

/// Anonymises and cuts mysqlsh dumps.
#[derive(Parser)]
#[command(version = VERSION, after_help = ENVIRONMENT)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write an anonymised copy of a dump, for util.loadDump
    #[command(after_help = ENVIRONMENT)]
    Transform {
        #[command(flatten)]
        common: Common,
        /// zstd level of rewritten data files
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(i32).range(1..=19))]
        zstd_level: i32,
        /// Dump directory
        dump: PathBuf,
        /// New dump directory
        out: PathBuf,
    },
    /// Load an anonymised dump into a server (needs local_infile=ON)
    #[command(after_help = ENVIRONMENT)]
    Import {
        #[command(flatten)]
        common: Common,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 3306)]
        port: u16,
        /// Unix socket, in place of host and port
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long, default_value = "root")]
        user: String,
        /// [default: PREFERRED; VERIFY_IDENTITY with --ssl-ca]
        #[arg(long, value_enum, ignore_case = true)]
        ssl_mode: Option<SslMode>,
        /// CA certificates (PEM), trusted beside the public CAs
        #[arg(long)]
        ssl_ca: Option<PathBuf>,
        /// Client certificate (PEM)
        #[arg(long, requires = "ssl_key")]
        ssl_cert: Option<PathBuf>,
        /// Client certificate's key (PEM)
        #[arg(long, requires = "ssl_cert")]
        ssl_key: Option<PathBuf>,
        /// Load schema OLD as NEW; repeatable
        #[arg(long, value_name = "OLD=NEW", value_parser = rename)]
        rename_schema: Vec<(String, String)>,
        /// Drop the schemas the dump loads into first, where they exist
        #[arg(long)]
        flush: bool,
        /// Dump directory
        dump: PathBuf,
    },
    /// Print the version
    Version,
}

#[derive(Args)]
struct Common {
    /// Ruleset
    #[arg(short, long, default_value = "myformer.yml")]
    config: PathBuf,
    /// Files worked on at once [default: CPUs]
    #[arg(long)]
    threads: Option<usize>,
}

impl Common {
    fn threads(&self) -> usize {
        self.threads
            .unwrap_or_else(|| thread::available_parallelism().map_or(4, |n| n.get()))
            .max(1)
    }

    fn key(&self) -> Result<Key> {
        match env::var("MYFORMER_SECRET") {
            Ok(secret) if !secret.is_empty() => Ok(Key::from_secret(secret.as_bytes())),
            _ => Key::random(),
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let log = Log::new(|line| eprintln!("{line}"));
    match run(cli, &log) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("myformer: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, log: &Log) -> Result<()> {
    match cli.command {
        Command::Transform {
            common,
            zstd_level,
            dump,
            out,
        } => {
            let config = Config::load(&common.config)?;
            let opts = transform::Options {
                dump,
                out,
                threads: common.threads(),
                zstd_level,
            };
            transform::run(&config, &common.key()?, &opts, log)
        }
        Command::Import {
            common,
            host,
            port,
            socket,
            user,
            ssl_mode,
            ssl_ca,
            ssl_cert,
            ssl_key,
            rename_schema,
            flush,
            dump,
        } => {
            let config = Config::load(&common.config)?;
            let opts = import::Options {
                dump,
                server: Server {
                    host,
                    port,
                    socket,
                    user,
                    password: env::var("MYSQL_PWD").ok(),
                    tls: Tls {
                        mode: ssl_mode,
                        ca: ssl_ca,
                        cert: ssl_cert,
                        key: ssl_key,
                    },
                },
                threads: common.threads(),
                flush,
                rename: rename_schema,
            };
            import::run(&config, &common.key()?, &opts, log)
        }
        Command::Version => {
            println!("myformer {VERSION}");
            Ok(())
        }
    }
}

fn rename(value: &str) -> Result<(String, String), String> {
    value
        .split_once('=')
        .map(|(old, new)| (old.to_string(), new.to_string()))
        .ok_or_else(|| "takes OLD=NEW".to_string())
}
