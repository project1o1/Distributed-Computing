use ppft::config::MS;
use ppft::{campaign, coordinator, supervisor, worker};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::exit;

const USAGE: &str = "usage:
  ppft supervisor  --dir DIR --port PORT --tasks N --work-ms MS --grace-ms MS
  ppft worker      --dir DIR --port PORT --id ID
  ppft campaign    --out DIR [--runs N] [--calibration-runs N] [--jobs N] [--tasks N] [--work-ms MS]
  ppft coordinator (started by the supervisor)";

struct Args(HashMap<String, String>);

impl Args {
    fn parse(args: &[String]) -> Option<Args> {
        let mut map = HashMap::new();
        for pair in args.chunks(2) {
            let [key, value] = pair else { return None };
            map.insert(key.strip_prefix("--")?.to_string(), value.clone());
        }
        Some(Args(map))
    }

    fn get<T: std::str::FromStr>(&self, key: &str, default: Option<T>) -> T {
        let parsed = match self.0.get(key) {
            Some(v) => v.parse().ok(),
            None => default,
        };
        parsed.unwrap_or_else(|| fail(&format!("missing or invalid --{key}")))
    }
}

fn fail(message: &str) -> ! {
    eprintln!("{message}\n{USAGE}");
    exit(2)
}

fn main() {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        fail("missing command");
    }
    let command = argv.remove(0);
    let resume = argv.last().is_some_and(|a| a == "--resume");
    if resume {
        argv.pop();
    }
    let args = Args::parse(&argv).unwrap_or_else(|| fail("bad arguments"));
    let dir = |key: &str| args.get::<PathBuf>(key, None);
    let code = match command.as_str() {
        "supervisor" => {
            let tasks: usize = args.get("tasks", None);
            if tasks > ppft::config::MAX_TASKS {
                fail("too many tasks");
            }
            if args.get::<u64>("work-ms", None) > ppft::config::MAX_WORK_MS {
                fail("--work-ms must be at most half the lease");
            }
            supervisor::run(supervisor::Config { dir: dir("dir"), coordinator_args: argv.clone() })
        }
        "coordinator" => coordinator::run(coordinator::Config {
            port: args.get("port", None),
            dir: dir("dir"),
            tasks: args.get("tasks", None),
            work_ms: args.get("work-ms", None),
            grace_ns: args.get::<u64>("grace-ms", None) * MS,
            resume,
        }),
        "worker" => worker::run(worker::Config {
            id: args.get("id", None),
            port: args.get("port", None),
            dir: dir("dir"),
        }),
        "campaign" => campaign::run(campaign::Config {
            runs: args.get("runs", Some(30)),
            calibration_runs: args.get("calibration-runs", Some(10)),
            jobs: args.get("jobs", Some(4)),
            tasks: args.get("tasks", Some(120)),
            work_ms: args.get("work-ms", Some(40)),
            out: dir("out"),
        })
        .unwrap_or_else(|e| {
            eprintln!("campaign failed: {e}");
            1
        }),
        _ => fail("unknown command"),
    };
    exit(code)
}
