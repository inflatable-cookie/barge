use std::collections::BTreeSet;
use std::fs::File;
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::time::Duration;

use barge::{Error, Result};
use barge_gateway::{Client, Route, RouteEntry};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::gateway_error;
use crate::{human::now_unix_ms, output::document};

pub(super) const ROUTES_SCHEMA: &str = "barge.gateway.routes/1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    schema: String,
    data: Routes,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Routes {
    routes: Vec<ExportEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportEntry {
    route: Route,
    // Explicit null is part of the export. Treating a missing deadline
    // as null could accidentally make a leased route permanent.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    expires_at_ms: Option<u64>,
    #[serde(rename = "tcp_addr", deserialize_with = "Deserialize::deserialize")]
    _tcp_addr: Option<SocketAddrV4>,
}

fn read(file: &Path) -> Result<Vec<(Route, Option<u64>)>> {
    let input = File::open(file).map_err(|error| {
        Error::usage(format!(
            "cannot open route export {}: {error}",
            file.display()
        ))
    })?;
    let export: Export = serde_json::from_reader(input).map_err(|error| {
        Error::usage(format!(
            "cannot read route export {}: {error}",
            file.display()
        ))
    })?;
    if export.schema != ROUTES_SCHEMA {
        return Err(Error::usage(format!(
            "expected route schema {ROUTES_SCHEMA}, got {:?}",
            export.schema
        )));
    }
    let mut names = BTreeSet::new();
    export
        .data
        .routes
        .into_iter()
        .map(|entry| {
            let mut route = entry.route;
            route.lease = None; // The absolute deadline in the export takes precedence.
            route
                .validate()
                .map_err(|error| Error::usage(format!("route {:?}: {error}", route.name)))?;
            if !names.insert(route.name.clone()) {
                return Err(Error::usage(format!("duplicate route {:?}", route.name)));
            }
            Ok((route, entry.expires_at_ms))
        })
        .collect()
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Validated,
    Registered { entry: RouteEntry },
    Skipped { warning: &'static str },
    Failed { error: String },
}

#[derive(Debug, Serialize)]
struct Report {
    name: String,
    #[serde(flatten)]
    outcome: Outcome,
}

async fn register(
    routes: Vec<(Route, Option<u64>)>,
    dry_run: bool,
    control: impl FnOnce() -> Result<PathBuf>,
) -> Result<Vec<Report>> {
    // An empty or entirely expired export needs no host. Recheck each lease
    // just before sending it so earlier registrations don't extend it.
    let now = now_unix_ms();
    let mut client = if !dry_run
        && routes
            .iter()
            .any(|(_, end)| end.is_none_or(|end| end > now))
    {
        Some(Client::connect(control()?).await.map_err(gateway_error)?)
    } else {
        None
    };
    let mut results = Vec::with_capacity(routes.len());
    for (mut route, end) in routes {
        let name = route.name.clone();
        route.lease = end.map(|end| Duration::from_millis(end.saturating_sub(now_unix_ms())));
        let outcome = if route.lease == Some(Duration::ZERO) {
            Outcome::Skipped {
                warning: "lease has expired",
            }
        } else {
            publish(route, client.as_mut()).await
        };
        results.push(Report { name, outcome });
    }
    Ok(results)
}

async fn publish(route: Route, client: Option<&mut Client>) -> Outcome {
    let Some(client) = client else {
        return Outcome::Validated;
    };
    match client.register(route).await {
        Ok(entry) => Outcome::Registered { entry },
        Err(error) => Outcome::Failed {
            error: error.to_string(),
        },
    }
}

pub(super) async fn run(
    file: &Path,
    dry_run: bool,
    json: bool,
    control: impl FnOnce() -> Result<PathBuf>,
) -> Result<()> {
    let results = register(read(file)?, dry_run, control).await?;
    if json {
        document(
            "barge.gateway.import/1",
            vec![("dry_run", json!(dry_run)), ("results", json!(results))],
        )?;
    } else {
        for Report { name, outcome } in &results {
            match outcome {
                Outcome::Validated => println!("validated route {name}"),
                Outcome::Registered { .. } => println!("added route {name}"),
                Outcome::Skipped { warning } => eprintln!("skipped route {name}: {warning}"),
                Outcome::Failed { error } => eprintln!("failed to add route {name}: {error}"),
            }
        }
    }
    if results
        .iter()
        .any(|report| matches!(report.outcome, Outcome::Failed { .. }))
    {
        return Err(Error::refused(
            "one or more gateway routes could not be registered",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use barge_gateway::{elect, Clock, Config, Election, Owner, TcpAlias};
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::time::SystemTime;

    #[derive(Debug)]
    struct FixedClock(SystemTime);

    impl Clock for FixedClock {
        fn now(&self) -> SystemTime {
            self.0
        }
    }

    #[tokio::test]
    async fn imports_the_routes_json_output_into_a_private_host() {
        // Oxide's scratch path can exceed the Unix socket address limit.
        let tmp = tempfile::Builder::new()
            .prefix("barge-gw-import-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let owner = Owner::new("fixture", "checkout").with_checkout("/project");
        let source_config = Config::private(tmp.path().join("source"))
            .with_clock(FixedClock(SystemTime::now() - Duration::from_secs(30)));
        let Election::Host(source) = elect(source_config).await.unwrap() else {
            panic!("expected private source host");
        };
        let Election::Host(target) = elect(Config::private(tmp.path().join("target")))
            .await
            .unwrap()
        else {
            panic!("expected private target host");
        };
        let from = source.endpoints().control.clone();
        let to = target.endpoints().control.clone();
        let (stop_source, source_shutdown) = tokio::sync::oneshot::channel();
        let (stop_target, target_shutdown) = tokio::sync::oneshot::channel();
        let source = tokio::spawn(source.serve(async {
            let _ = source_shutdown.await;
        }));
        let target = tokio::spawn(target.serve(async {
            let _ = target_shutdown.await;
        }));
        let mut source_client = Client::connect(from).await.unwrap();
        let mut route = Route::tcp_only(
            "db.test",
            TcpAlias {
                bind: "127.0.0.1:0".parse().unwrap(),
                target: "127.0.0.1:3000".to_owned(),
            },
            owner,
        );
        route.lease = Some(Duration::from_secs(120));
        let original = source_client.register(route).await.unwrap();
        let file = tmp.path().join("routes.json");
        super::super::write_routes_json(
            File::create(&file).unwrap(),
            &source_client.list().await.unwrap(),
        )
        .unwrap();

        run(&file, true, true, || panic!("dry-run must not connect"))
            .await
            .unwrap();
        let mut target_client = Client::connect(&to).await.unwrap();
        assert!(target_client.list().await.unwrap().is_empty());
        run(&file, false, true, || Ok(to)).await.unwrap();
        let registered = target_client.list().await.unwrap().pop().unwrap();
        assert_eq!(registered.route.owner, original.route.owner);
        assert_eq!(registered.route.tcp, original.route.tcp);
        assert_ne!(registered.tcp_addr, original.tcp_addr);
        assert!(registered.route.lease.unwrap() <= Duration::from_secs(90));
        assert!(registered.expires_at_ms.is_some());

        stop_source.send(()).unwrap();
        stop_target.send(()).unwrap();
        source.await.unwrap();
        target.await.unwrap();
    }

    #[tokio::test]
    async fn accepts_effigy_checkout_fixture_and_skips_expired_lease() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let fixture = r#"{
            "schema":"barge.gateway.routes/1",
            "data":{"routes":[{
                "route":{"name":"db.test","upstream":null,"tls":false,
                         "tcp":{"bind":"127.1.0.9:0","target":"127.0.0.1:5432"},
                         "owner":{"tool":"effigy","token":"/p","checkout":"/p"},
                         "lease":{"secs":100,"nanos":0}},
                "expires_at_ms":1,"tcp_addr":"127.1.0.9:12345"
            }]}
        }"#;
        std::fs::write(file.path(), fixture).unwrap();
        let routes = read(file.path()).unwrap();
        assert_eq!(
            routes[0].0.owner,
            Owner::new("effigy", "/p").with_checkout("/p")
        );
        assert_eq!(routes[0].0.tcp.as_ref().unwrap().bind.port(), 0);
        let reports = register(routes, false, || {
            panic!("expired routes do not need a host")
        })
        .await
        .unwrap();
        assert!(matches!(reports[0].outcome, Outcome::Skipped { .. }));
        assert_eq!(reports[0].name, "db.test");

        let mut missing_deadline: serde_json::Value = serde_json::from_str(fixture).unwrap();
        missing_deadline["data"]["routes"][0]
            .as_object_mut()
            .unwrap()
            .remove("expires_at_ms");
        std::fs::write(file.path(), missing_deadline.to_string()).unwrap();
        assert!(read(file.path())
            .unwrap_err()
            .message()
            .contains("missing field `expires_at_ms`"));

        std::fs::write(file.path(), fixture.replace("routes/1", "routes/2")).unwrap();
        assert!(read(file.path())
            .unwrap_err()
            .message()
            .contains("expected route schema"));
        std::fs::write(file.path(), fixture.replace("\"/p\"", "\"relative\"")).unwrap();
        assert!(read(file.path())
            .unwrap_err()
            .message()
            .contains("checkout must be an absolute path"));
    }
}
