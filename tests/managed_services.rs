#![cfg(any(target_os = "linux", target_os = "macos"))]
//! The run network and the detached Chromium sidecar: durable intent before
//! every mutation, strict ownership checks, and containers-before-network
//! cleanup through the frozen selection.
#[path = "fixtures/bounded.rs"]
mod bounded;
#[path = "fixtures/canonical_temp.rs"]
mod tempfile;

#[path = "fixtures/fake_guard.rs"]
mod fake_guard;
use pithos::{
    broker::{journal::State, resources::ResourceManifest},
    docker::{
        AppInputs, BrowserInputs, GatewayInputs, HostIdentity, ImmutableImageId, ManagedDocker,
        PostgresImage, PostgresInputs, RunNetwork,
    },
    lifecycle::Shutdown,
};
use std::{
    fs,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::PathBuf,
};

const ENTRYPOINT: &str = r#"["/usr/bin/tini","--","node","runtime/server.mjs"]"#;

fn image() -> ImmutableImageId {
    ImmutableImageId::new(&format!("sha256:{}", "e".repeat(64))).unwrap()
}
fn app_image() -> ImmutableImageId {
    ImmutableImageId::new(&format!("sha256:{}", "a".repeat(64))).unwrap()
}
fn pg_image() -> PostgresImage {
    PostgresImage {
        id: ImmutableImageId::new(&format!("sha256:{}", "d".repeat(64))).unwrap(),
        volumes: vec!["/var/lib/postgresql/data".into()],
    }
}
fn identity() -> HostIdentity {
    HostIdentity::effective().unwrap()
}
fn seccomp_bytes() -> &'static [u8] {
    pithos::browser::assets::FILES
        .iter()
        .find(|(name, _)| *name == "runtime/seccomp.json")
        .unwrap()
        .1
}

struct Fixture {
    root: tempfile::TempDir,
    executable: PathBuf,
    config: PathBuf,
    server: PathBuf,
    seccomp: PathBuf,
    _socket: UnixListener,
    _serial: bounded::Permit<'static>,
}
static SERIAL: bounded::Bounded = bounded::Bounded::new(4);
impl Fixture {
    fn new() -> Self {
        let serial = SERIAL.acquire();
        let root = tempfile::tempdir().unwrap();
        for name in ["config", "run", "private", "state"] {
            fs::create_dir(root.path().join(name)).unwrap();
            fs::set_permissions(root.path().join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let server = root.path().join("private/server.json");
        let seccomp = root.path().join("private/seccomp.json");
        fs::write(&server, b"{}").unwrap();
        fs::write(&seccomp, seccomp_bytes()).unwrap();
        for file in [&server, &seccomp] {
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let executable = root.path().join("docker");
        let script = r#"#!/usr/bin/python3
import csv, json, os, pathlib, sys
root = pathlib.Path(__ROOT__)
state = root/'state'
a = sys.argv[5:]
with (root/'calls').open('a') as f: f.write(json.dumps(a)+'\n')
def mode(name): return (root/name).exists()
def emit(value): print(json.dumps(value))
def load(kind):
    return {p.stem: json.loads(p.read_text()) for p in state.glob(kind+'-*.json')}
def save(kind, name, value): (state/(kind+'-'+name+'.json')).write_text(json.dumps(value))
def next_id():
    # Docker never reuses an ID, even after removal.
    counter = root/'id-counter'
    n = int(counter.read_text()) + 1 if counter.exists() else 1
    counter.write_text(str(n))
    return format(n, '064x')
def anchored(f, prefix):
    k, v = f.split('=', 1)
    return k, v[len(prefix):-1] if k == 'name' else v
if a[0] == 'info':
    emit({'id':'daemon-one','os_type':'linux','security_options':[]})
elif a[:2] == ['image','inspect'] and a[-1] == __APP_IMAGE__:
    emit({'id':__APP_IMAGE__,'volumes':{'/data':{}} if mode('app-volume') else None,
          'labels':{'io.pithos.broker.app.run':'run-1','io.pithos.broker.app.logical':'other' if mode('app-foreign') else 'api'}})
elif a[:2] == ['image','inspect']:
    assert a[-1] == __IMAGE__
    emit({'id':__IMAGE__,'user':__USER__,'volumes':None,
          'env':['HOME=/tmp/browser-home','USER=browser','LOGNAME=browser'],
          'labels':{'io.pithos.broker.browser-fingerprint':__HASH__}})
elif a[:2] == ['network','create']:
    if mode('network-create-fails'): sys.exit(1)
    labels = dict(a[i+1].split('=',1) for i,v in enumerate(a) if v=='--label')
    assert a[a.index('--driver')+1] == 'bridge'
    n = {'id':next_id(),'name':a[-1],'driver':'bridge','scope':'local','internal':False,
         'attachable':False,'ingress':False,'labels':labels}
    if mode('foreign-network-label'): n['labels']['io.pithos.probe.run'] = 'foreign'
    save('net', a[-1], n)
    print(n['id'])
elif a[:2] == ['network','ls']:
    k, v = anchored(a[a.index('--filter')+1], '^')
    for n in load('net').values():
        if n[k] == v: emit(n['id'])
elif a[:2] == ['network','inspect']:
    n = next(n for n in load('net').values() if n['id'] == a[-1])
    attached = {c['id']: {} for c in load('ctr').values() if c['host']['NetworkMode'] == n['name']}
    if mode('foreign-attached'): attached['f'*64] = {}
    emit(dict(n, containers=attached))
elif a[:2] == ['network','rm']:
    n = next(n for n in load('net').values() if n['id'] == a[-1])
    assert not any(c['host']['NetworkMode'] == n['name'] for c in load('ctr').values()), 'network in use'
    (state/('net-'+n['name']+'.json')).unlink()
elif a[0] == 'run':
    manifest = json.loads((root/'run/resources.json').read_text())
    journal = json.loads((root/'run/journal.json').read_text())
    name = a[a.index('--name')+1]
    r = next(r for r in manifest['resources'] if r['name'] == name)
    assert next(j for j in journal['records'] if j['request_id'] == r['request_id'])['state'] == 'running'
    (root/'run-args').write_text(json.dumps(a))
    def opts(k): return [a[i+1] for i,v in enumerate(a) if v == k]
    labels = dict(v.split('=',1) for v in opts('--label'))
    security = []
    for v in opts('--security-opt'):
        security.append('seccomp=' + pathlib.Path(v[8:]).read_text() if v.startswith('seccomp=') else v)
    if '--security-opt=no-new-privileges' in a: security.insert(0, 'no-new-privileges')
    mounts = []; hosts = []
    for v in opts('--mount'):
        kv = dict((p.split('=',1)+[''])[:2] for p in next(csv.reader([v])))
        if kv['type'] == 'tmpfs':
            # Docker's real shapes: actual mounts vs. the configured HostConfig.Mounts.
            mounts.append({'Type':'tmpfs','Source':'','Destination':kv['destination'],'Mode':'','RW':True,'Propagation':''})
            hosts.append({'Type':'tmpfs','Target':kv['destination'],'TmpfsOptions':{'Mode':int(kv['tmpfs-mode'],8)}})
            continue
        ro = 'readonly' in kv
        mounts.append({'Type':'bind','Source':kv['source'],'Destination':kv['target'],'RW':not ro,'Propagation':'rprivate'})
        hosts.append({'Type':'bind','Source':kv['source'],'Target':kv['target'],'ReadOnly':ro})
    env = [l for f in opts('--env-file') for l in pathlib.Path(f).read_text().splitlines()]
    tmpfs = dict(v.split(':',1) for v in opts('--tmpfs'))
    ports = {p.split('::')[1]+'/tcp':[{'HostIp':'127.0.0.1','HostPort':''}] for p in opts('-p') if p.startswith('127.0.0.1::')}
    unit = {'k':1<<10,'m':1<<20,'g':1<<30}
    size = lambda k, d=None: next((int(v.split('=')[1][:-1])*unit[v[-1]] for v in a if v.startswith(k+'=')), d)
    at = next(i for i,v in enumerate(a) if v.startswith('sha256:'))
    image, cmd = a[at], a[at+1:] or None
    app = image == __APP_IMAGE__
    pg = image == __PG_IMAGE__
    cid = next_id()
    entry = opts('--entrypoint') if '--entrypoint' in a else ['docker-entrypoint.sh'] if pg else ['/app/server'] if app else json.loads(__ENTRYPOINT__)
    if '--entrypoint' in a: at = a.index('--mount', a.index('--entrypoint')) + 2; image, cmd = a[at], a[at+1:] or None
    if pg: cmd = cmd or ['postgres']
    c = {'id':cid,'name':'/'+name,'image':image,
         'config':{'Image':image,'User':a[a.index('--user')+1],'Entrypoint':entry,'Cmd':cmd,'Env':env+['PG_MAJOR=17'],
                   'Labels':labels,'Volumes':None,'Tty':False,'OpenStdin':False,'WorkingDir':'/opt/pithos-browser'},
         'host':{'NetworkMode':a[a.index('--network')+1],'ReadonlyRootfs':'--read-only' in a,'Privileged':False,
                 'AutoRemove':False,'RestartPolicy':{'Name':'no','MaximumRetryCount':0},'CapDrop':['ALL'],
                 'SecurityOpt':security,'CapAdd':None,'GroupAdd':None,'Binds':None,'Devices':None,'PidMode':'',
                 'IpcMode':'private','UsernsMode':'','Mounts':hosts,'ExtraHosts':None,'Tmpfs':tmpfs,
                 'PortBindings':ports,'PublishAllPorts':False,'ShmSize':size('--shm-size',64<<20),
                 'Memory':size('--memory'),'PidsLimit':int(a[a.index('--pids-limit')+1]) if '--pids-limit' in a else int(next(v.split('=')[1] for v in a if v.startswith('--pids-limit=')))},
         'mounts':mounts,
         'aliases':opts('--network-alias'),
         'state':{'Status':'running','Running':True,'ExitCode':0,'Error':'','OOMKilled':False,'Dead':False,
                  'Health':{'Status':'unhealthy' if mode('unhealthy') else 'healthy'}}}
    if app or pg: del c['state']['Health']
    if mode('exits') or (app and mode('app-exits')): c['state'].update({'Status':'exited','Running':False,'ExitCode':3 if app else 1})
    if mode('tampered-browser') or (app and mode('tampered-app')) or (pg and mode('tampered-pg')): c['host']['CapAdd'] = ['SYS_ADMIN']
    save('ctr', name, c)
    print(cid)
elif a[:2] == ['container','ls']:
    k, v = anchored(a[a.index('--filter')+1], '^/')
    for c in load('ctr').values():
        if (k == 'id' and c['id'] == v) or (k == 'name' and c['name'] == '/'+v): emit(c['id'])
elif a[:2] == ['container','inspect'] and 'NetworkSettings.Ports' in a[3]:
    c = next(c for c in load('ctr').values() if c['id'] == a[-1])
    host = '0.0.0.0' if mode('gateway-public') else '127.0.0.1'
    emit({'id':c['id'],'ports':{k:[{'HostIp':host,'HostPort':'49160'}] for k in c['host']['PortBindings']}})
elif a[:2] == ['container','inspect'] and '.State.Running' in a[3]:
    emit(next(c for c in load('ctr').values() if c['id'] == a[-1])['state']['Running'])
elif a[:2] == ['container','inspect']:
    emit(next(c for c in load('ctr').values() if c['id'] == a[-1]))
elif a[0] == 'logs':
    assert a[1] == '--tail' and 1 <= int(a[2]) <= 200
    assert any(c['id'] == a[-1] for c in load('ctr').values())
    if mode('huge-logs'): sys.stdout.write('x'*200000)
    else: sys.stdout.write('listening on 8080\n'); sys.stderr.write('warn: dev mode\n')
elif a[:2] == ['container','rm']:
    assert a[2] == '--force'
    c = next(c for c in load('ctr').values() if c['id'] == a[-1])
    (state/('ctr-'+c['name'][1:]+'.json')).unlink()
else:
    sys.exit(99)
"#
        .replace("__ROOT__", &serde_json::to_string(root.path()).unwrap())
        .replace("__ENTRYPOINT__", &serde_json::to_string(ENTRYPOINT).unwrap())
        .replace("__APP_IMAGE__", &serde_json::to_string(app_image().as_str()).unwrap())
        .replace("__PG_IMAGE__", &serde_json::to_string(pg_image().id.as_str()).unwrap())
        .replace("__IMAGE__", &serde_json::to_string(image().as_str()).unwrap())
        .replace("__USER__", &serde_json::to_string(&identity().docker_user()).unwrap())
        .replace(
            "__HASH__",
            &serde_json::to_string(&pithos::browser::assets::fingerprint_with_identity(identity()))
                .unwrap(),
        );
        fs::write(
            &executable,
            fake_guard::hooked(&script, fake_guard::PY_HOOK),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        fake_guard::install(root.path());
        let socket = UnixListener::bind(root.path().join("socket")).unwrap();
        Self {
            config: root.path().join("config"),
            root,
            executable,
            server,
            seccomp,
            _socket: socket,
            _serial: serial,
        }
    }
    fn docker(&self) -> ManagedDocker {
        let mut docker = ManagedDocker::new(
            &self.executable,
            &format!("unix://{}", self.root.path().join("socket").display()),
            &self.config,
            Shutdown::new(),
        )
        .unwrap();
        docker.configure_host_guard(&image(), std::collections::BTreeSet::from([5432]));
        docker
    }
    fn manifest(&self) -> ResourceManifest {
        ResourceManifest::open(&self.root.path().join("run"), "run-1").unwrap()
    }
    fn set(&self, mode: &str) {
        fs::write(self.root.path().join(mode), b"").unwrap();
    }
    fn inputs(&self) -> (ImmutableImageId, PathBuf, PathBuf) {
        (image(), self.server.clone(), self.seccomp.clone())
    }
    fn calls(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.root.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    fn mutations(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| {
                matches!(
                    (c[0].as_str(), c.get(1).map(String::as_str)),
                    ("run", _) | ("network", Some("create" | "rm")) | ("container", Some("rm"))
                )
            })
            .map(|c| format!("{} {}", c[0], c[1]))
            .collect()
    }
    fn live(&self) -> usize {
        fs::read_dir(self.root.path().join("state"))
            .unwrap()
            .count()
    }
    fn run_args(&self) -> Vec<String> {
        serde_json::from_slice(&fs::read(self.root.path().join("run-args")).unwrap()).unwrap()
    }
    /// The guarded container's `--network`, after checking that its holder
    /// joined `network` under `alias`.
    fn guarded(&self, args: &[String], network: &str, alias: &str) -> String {
        let value = args[args.iter().position(|a| a == "--network").unwrap() + 1].clone();
        let holder = fake_guard::holder(self.root.path(), &value);
        let pairs: Vec<_> = holder
            .windows(2)
            .map(|w| (w[0].as_str(), w[1].as_str()))
            .collect();
        assert!(pairs.contains(&("--network", network)), "{holder:?}");
        assert!(pairs.contains(&("--network-alias", alias)), "{holder:?}");
        assert!(!args.iter().any(|a| a == "--network-alias"), "{args:?}");
        value
    }
}

fn start(
    f: &Fixture,
    docker: &mut ManagedDocker,
    manifest: &mut ResourceManifest,
) -> Result<(), pithos::docker::OwnedProbeError> {
    let network = docker.create_run_network(manifest, "network-1")?;
    let (image, server, seccomp) = f.inputs();
    docker.start_browser(
        manifest,
        "browser-1",
        &network,
        BrowserInputs {
            image: &image,
            identity: identity(),
            server: &server,
            seccomp: &seccomp,
        },
    )
}

#[test]
fn network_and_sidecar_are_owned_then_removed_containers_first() {
    let f = Fixture::new();
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    start(&f, &mut docker, &mut manifest).unwrap();
    assert_eq!(f.live(), 2);
    assert!(!manifest.is_settled(), "live sidecar and network are debt");
    docker.reconcile_resources(&mut manifest).unwrap();
    assert!(manifest.is_settled());
    assert_eq!(f.live(), 0);
    assert_eq!(
        f.mutations(),
        ["network create", "run -d", "container rm", "network rm"]
    );
    assert!(
        manifest
            .records()
            .iter()
            .all(|r| r.state() == State::Succeeded)
    );
    // Reopening restores the same settled evidence without replay.
    drop(manifest);
    assert!(f.manifest().is_settled());
}

#[test]
fn sidecar_argv_is_the_hardened_legacy_policy_on_the_run_network() {
    {
        let f = Fixture::new();
        let mut docker = f.docker();
        let mut manifest = f.manifest();
        start(&f, &mut docker, &mut manifest).unwrap();
        let args = f.run_args();
        let name = &args[args.iter().position(|a| a == "--name").unwrap() + 1];
        let run_network = &f
            .calls()
            .into_iter()
            .find(|c| c[..2] == ["network", "create"])
            .unwrap();
        let run_network = run_network.last().unwrap();
        assert!(name.starts_with("pithos-probe-") && run_network.starts_with("pithos-probe-"));
        let network = &f.guarded(&args, run_network, "browser");
        let mut expected: Vec<String> = [
            "run",
            "-d",
            "--pull=never",
            "--name",
            name,
            "--label",
            &format!("io.pithos.probe.name={name}"),
            "--label",
            "io.pithos.probe.request=browser-1",
            "--label",
            "io.pithos.probe.run=run-1",
            "--network",
            network,
            "--user",
            &identity().docker_user(),
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--security-opt",
            &format!("seccomp={}", f.seccomp.display()),
            "--read-only",
            "--shm-size=512m",
            "--memory=2g",
            "--pids-limit=512",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=512m,mode=1777",
            "--mount",
            // The shared helper quotes the source, as for every broker bind.
            &format!(
                "type=bind,\"source={}\",target=/run/pithos-browser/server.json,readonly",
                f.server.display()
            ),
        ]
        .map(str::to_owned)
        .to_vec();
        expected.push(image().as_str().into());
        assert_eq!(args, expected);
        for forbidden in [
            "--privileged",
            "docker.sock",
            "/workspace",
            "/home/pi",
            "--cap-add",
            "6080",
        ] {
            assert!(!args.iter().any(|a| a.contains(forbidden)), "{forbidden}");
        }
        docker.reconcile_resources(&mut manifest).unwrap();
    }
}

#[test]
fn unhealthy_or_exited_sidecar_fails_start_and_cleanup_still_removes_all() {
    for failure in ["unhealthy", "exits"] {
        let f = Fixture::new();
        f.set(failure);
        let mut docker = f.docker();
        let mut manifest = f.manifest();
        assert!(start(&f, &mut docker, &mut manifest).is_err(), "{failure}");
        docker.reconcile_resources(&mut manifest).unwrap();
        assert!(manifest.is_settled(), "{failure}");
        assert_eq!(f.live(), 0, "{failure}");
    }
}

#[test]
fn tampered_sidecar_is_quarantined_never_removed() {
    let f = Fixture::new();
    f.set("tampered-browser");
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    assert!(start(&f, &mut docker, &mut manifest).is_err());
    assert!(docker.reconcile_resources(&mut manifest).is_err());
    assert!(!manifest.is_settled());
    assert!(!f.mutations().contains(&"container rm".to_string()));
    // The network stays too: it cannot be emptied while the sidecar is unknown.
    assert!(!f.mutations().contains(&"network rm".to_string()));
}

#[test]
fn foreign_network_state_is_never_removed() {
    for foreign in ["foreign-network-label", "foreign-attached"] {
        let f = Fixture::new();
        f.set(foreign);
        let mut docker = f.docker();
        let mut manifest = f.manifest();
        let _ = start(&f, &mut docker, &mut manifest);
        assert!(
            docker.reconcile_resources(&mut manifest).is_err(),
            "{foreign}"
        );
        assert!(!manifest.is_settled(), "{foreign}");
        assert!(
            !f.mutations().contains(&"network rm".to_string()),
            "{foreign}"
        );
    }
}

#[test]
fn seccomp_profile_must_be_the_bundled_one() {
    let f = Fixture::new();
    fs::write(&f.seccomp, b"{\"defaultAction\":\"SCMP_ACT_ALLOW\"}").unwrap();
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    assert!(start(&f, &mut docker, &mut manifest).is_err());
    assert!(!f.mutations().contains(&"run -d".to_string()));
    docker.reconcile_resources(&mut manifest).unwrap();
    assert_eq!(f.live(), 0);
}

#[test]
fn debug_output_never_names_private_paths() {
    let f = Fixture::new();
    let (image, server, seccomp) = f.inputs();
    let inputs = BrowserInputs {
        image: &image,
        identity: identity(),
        server: &server,
        seccomp: &seccomp,
    };
    let text = format!("{inputs:?}");
    assert!(!text.contains(server.to_str().unwrap()));
}

fn command() -> Vec<String> {
    ["/app/server", "--port", "8080"]
        .map(str::to_owned)
        .to_vec()
}

fn run_app(
    docker: &mut ManagedDocker,
    manifest: &mut ResourceManifest,
    network: &RunNetwork,
    request: &str,
) -> Result<String, pithos::docker::OwnedProbeError> {
    docker.start_app(
        manifest,
        request,
        AppInputs {
            image: &app_image(),
            app: "api",
            network,
            command: &command(),
        },
    )
}

#[test]
fn app_runs_hardened_on_the_run_network_under_a_stable_host_name() {
    let f = Fixture::new();
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    let host = run_app(&mut docker, &mut manifest, &network, "app-1").unwrap();
    assert!(host.starts_with("pithos-app-") && host.len() == "pithos-app-".len() + 32);
    let args = f.run_args();
    let name = &args[args.iter().position(|a| a == "--name").unwrap() + 1];
    let guarded = f.guarded(&args, network.name(), &host);
    let mut expected: Vec<String> = [
        "run",
        "-d",
        "--pull=never",
        "--name",
        name,
        "--label",
        &format!("io.pithos.probe.name={name}"),
        "--label",
        "io.pithos.probe.request=app-1",
        "--label",
        "io.pithos.probe.run=run-1",
        "--network",
        &guarded,
        "--user",
        "65532:65532",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--read-only",
        "--memory=1g",
        "--pids-limit=256",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
        app_image().as_str(),
    ]
    .map(str::to_owned)
    .to_vec();
    expected.extend(command());
    assert_eq!(args, expected);
    for forbidden in [
        "-p",
        "--publish",
        "--mount",
        "-v",
        "--privileged",
        "--env",
        "-e",
    ] {
        assert!(!args.iter().any(|a| a == forbidden), "{forbidden}");
    }
    let state = docker.app_status(&manifest, "app-1").unwrap();
    assert!(state.running && state.exit_code.is_none());
    // The same host name for the same run and app, whatever the request.
    docker.stop_app(&mut manifest, "app-1").unwrap();
    let again = run_app(&mut docker, &mut manifest, &network, "app-2").unwrap();
    assert_eq!(again, host);
    docker.reconcile_resources(&mut manifest).unwrap();
    assert!(manifest.is_settled());
    assert_eq!(f.live(), 0);
}

#[test]
fn stop_removes_only_that_app_and_is_idempotent() {
    let f = Fixture::new();
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    run_app(&mut docker, &mut manifest, &network, "app-1").unwrap();
    docker.stop_app(&mut manifest, "app-1").unwrap();
    assert_eq!(f.live(), 1, "only the network remains");
    docker.stop_app(&mut manifest, "app-1").unwrap();
    assert!(docker.app_status(&manifest, "app-1").is_err());
    assert!(
        docker.stop_app(&mut manifest, "network-1").is_err(),
        "never stops non-apps"
    );
    docker.reconcile_resources(&mut manifest).unwrap();
    assert_eq!(f.live(), 0);
}

#[test]
fn exited_app_stays_for_status_and_logs_until_cleanup() {
    let f = Fixture::new();
    f.set("app-exits");
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    assert!(run_app(&mut docker, &mut manifest, &network, "app-1").is_err());
    let state = docker.app_status(&manifest, "app-1").unwrap();
    assert!(!state.running);
    assert_eq!(state.exit_code, Some(3));
    let logs = docker.app_logs(&manifest, "app-1", 50).unwrap();
    assert!(logs.text.contains("listening on 8080") && logs.text.contains("warn: dev mode"));
    assert!(!logs.truncated);
    docker.reconcile_resources(&mut manifest).unwrap();
    assert_eq!(f.live(), 0);
}

#[test]
fn logs_are_bounded_and_the_tail_is_capped() {
    let f = Fixture::new();
    f.set("huge-logs");
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    run_app(&mut docker, &mut manifest, &network, "app-1").unwrap();
    let logs = docker.app_logs(&manifest, "app-1", 10_000).unwrap();
    assert!(logs.truncated && logs.text.len() <= 64 * 1024);
    docker.reconcile_resources(&mut manifest).unwrap();
}

#[test]
fn foreign_or_volume_images_never_run() {
    for mode in ["app-volume", "app-foreign"] {
        let f = Fixture::new();
        f.set(mode);
        let mut docker = f.docker();
        let mut manifest = f.manifest();
        let network = docker
            .create_run_network(&mut manifest, "network-1")
            .unwrap();
        assert!(
            run_app(&mut docker, &mut manifest, &network, "app-1").is_err(),
            "{mode}"
        );
        assert!(!f.mutations().contains(&"run -d".to_string()), "{mode}");
        docker.reconcile_resources(&mut manifest).unwrap();
    }
}

#[test]
fn tampered_app_is_quarantined_never_removed() {
    let f = Fixture::new();
    f.set("tampered-app");
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    assert!(run_app(&mut docker, &mut manifest, &network, "app-1").is_err());
    assert!(docker.reconcile_resources(&mut manifest).is_err());
    assert!(!f.mutations().contains(&"container rm".to_string()));
}

/// Fake-boundary end-to-end for the browser-tests-an-app flow: Chromium and
/// the app share one run network, nothing is published, and cleanup removes
/// both containers before that network.
#[test]
fn app_and_sidecar_share_the_run_network_and_nothing_is_published() {
    let f = Fixture::new();
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    let (image, server, seccomp) = f.inputs();
    docker
        .start_browser(
            &mut manifest,
            "browser-1",
            &network,
            BrowserInputs {
                image: &image,
                identity: identity(),
                server: &server,
                seccomp: &seccomp,
            },
        )
        .unwrap();
    let host = run_app(&mut docker, &mut manifest, &network, "app-1").unwrap();
    let runs: Vec<Vec<String>> = f.calls().into_iter().filter(|c| c[0] == "run").collect();
    assert_eq!(runs.len(), 2);
    let value = |args: &[String], flag: &str| -> Vec<String> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].clone())
            .collect()
    };
    let sidecar = f.guarded(&runs[0], network.name(), "browser");
    let app = f.guarded(&runs[1], network.name(), &host);
    // Both get the project's host allowlist, and nothing more.
    for guarded in [sidecar, app] {
        let holder = fake_guard::holder_name(f.root.path(), &guarded);
        assert_eq!(fake_guard::allowed_ports(f.root.path(), &holder), [5432]);
    }
    assert!(value(&runs[0], "-p").is_empty() && value(&runs[0], "--publish").is_empty());
    assert!(value(&runs[1], "-p").is_empty() && value(&runs[1], "--publish").is_empty());
    assert_eq!(f.live(), 3);
    docker.reconcile_resources(&mut manifest).unwrap();
    assert!(manifest.is_settled());
    assert_eq!(f.live(), 0);
    let mutations = f.mutations();
    assert_eq!(mutations.last().map(String::as_str), Some("network rm"));
    assert_eq!(mutations.iter().filter(|m| *m == "container rm").count(), 2);
}

fn pg_env(f: &Fixture) -> PathBuf {
    let path = f.root.path().join("private/postgres.env");
    fs::write(
        &path,
        "POSTGRES_PASSWORD=secret\nPOSTGRES_DB=app\nPGDATA=/var/lib/postgresql/data/pithos\n",
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn run_pg(
    f: &Fixture,
    docker: &mut ManagedDocker,
    manifest: &mut ResourceManifest,
    network: &RunNetwork,
) -> Result<String, pithos::docker::OwnedProbeError> {
    run_pg_with(f, docker, manifest, network, None)
}

fn run_pg_with(
    f: &Fixture,
    docker: &mut ManagedDocker,
    manifest: &mut ResourceManifest,
    network: &RunNetwork,
    max_connections: Option<u32>,
) -> Result<String, pithos::docker::OwnedProbeError> {
    let env = pg_env(f);
    docker.start_postgres(
        manifest,
        "postgres-1",
        PostgresInputs {
            image: &pg_image(),
            network,
            database: "app",
            env_file: &env,
            max_connections,
        },
    )
}

#[test]
fn postgres_runs_hardened_on_tmpfs_and_is_removed_before_the_network() {
    let f = Fixture::new();
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    let host = run_pg(&f, &mut docker, &mut manifest, &network).unwrap();
    assert_eq!(host, "pithos-postgres");
    let args = f.run_args();
    let name = &args[args.iter().position(|a| a == "--name").unwrap() + 1];
    let guarded = f.guarded(&args, network.name(), "pithos-postgres");
    let expected: Vec<String> = [
        "run",
        "-d",
        "--pull=never",
        "--name",
        name,
        "--label",
        &format!("io.pithos.probe.name={name}"),
        "--label",
        "io.pithos.probe.request=postgres-1",
        "--label",
        "io.pithos.probe.run=run-1",
        "--network",
        &guarded,
        "--user",
        "65532:65532",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--read-only",
        "--memory=1g",
        "--pids-limit=256",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
        // Every image VOLUME is covered, or Docker makes an anonymous volume.
        "--mount",
        "type=tmpfs,destination=/var/lib/postgresql/data,tmpfs-mode=1777",
        "--mount",
        "type=tmpfs,destination=/var/run/postgresql,tmpfs-mode=1777",
        // The password never appears in argv.
        "--env-file",
        f.root.path().join("private/postgres.env").to_str().unwrap(),
        pg_image().id.as_str(),
    ]
    .map(str::to_owned)
    .to_vec();
    assert_eq!(args, expected);
    assert!(!args.iter().any(|a| a.contains("secret")));
    assert_eq!(f.live(), 2);
    docker.reconcile_resources(&mut manifest).unwrap();
    assert!(manifest.is_settled());
    assert_eq!(f.live(), 0);
    assert_eq!(
        f.mutations(),
        ["network create", "run -d", "container rm", "network rm"]
    );
}

#[test]
fn postgres_connection_limit_is_a_fixed_command_and_checked_on_inspect() {
    let f = Fixture::new();
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    run_pg_with(&f, &mut docker, &mut manifest, &network, Some(500)).unwrap();
    let args = f.run_args();
    // Every connection is a server process, and the data lives in tmpfs inside the
    // same memory limit: both limits grow with the connection count.
    assert!(args.contains(&"--memory=2g".to_string()), "{args:?}");
    assert!(args.contains(&"--pids-limit=564".to_string()), "{args:?}");
    let image = args
        .iter()
        .position(|a| a == pg_image().id.as_str())
        .unwrap();
    assert_eq!(
        &args[image + 1..],
        ["postgres", "-c", "max_connections=500"]
    );
    // The inspected Cmd matches the recorded spec, so removal is authorized.
    docker.reconcile_resources(&mut manifest).unwrap();
    assert!(manifest.is_settled());
    assert_eq!(f.live(), 0);
}

#[test]
fn tampered_postgres_is_quarantined_never_removed() {
    let f = Fixture::new();
    f.set("tampered-pg");
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    assert!(run_pg(&f, &mut docker, &mut manifest, &network).is_err());
    assert!(docker.reconcile_resources(&mut manifest).is_err());
    assert!(!f.mutations().contains(&"container rm".to_string()));
}

#[test]
fn a_shared_env_file_is_refused_before_any_container() {
    let f = Fixture::new();
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    let network = docker
        .create_run_network(&mut manifest, "network-1")
        .unwrap();
    let env = pg_env(&f);
    fs::set_permissions(&env, fs::Permissions::from_mode(0o644)).unwrap();
    let result = docker.start_postgres(
        &mut manifest,
        "postgres-1",
        PostgresInputs {
            image: &pg_image(),
            network: &network,
            database: "app",
            env_file: &env,
            max_connections: None,
        },
    );
    assert!(result.is_err());
    assert_eq!(f.mutations(), ["network create"]);
}

fn gateway_script(f: &Fixture, bytes: &[u8]) -> PathBuf {
    let path = f.server.with_file_name("gateway.mjs");
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}
fn bundled_gateway() -> &'static [u8] {
    pithos::browser::assets::FILES
        .iter()
        .find(|(name, _)| *name == "runtime/gateway.mjs")
        .unwrap()
        .1
}
fn start_gateway(
    docker: &mut ManagedDocker,
    manifest: &mut ResourceManifest,
    script: &std::path::Path,
) -> Result<u16, pithos::docker::OwnedProbeError> {
    let network = docker.create_run_network(manifest, "network-1")?;
    docker.start_gateway(
        manifest,
        "browser-1",
        &network,
        GatewayInputs {
            image: &image(),
            identity: identity(),
            script,
        },
    )
}

#[test]
fn gateway_is_locked_down_and_published_only_on_loopback() {
    let f = Fixture::new();
    let script = gateway_script(&f, bundled_gateway());
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    assert_eq!(
        start_gateway(&mut docker, &mut manifest, &script).unwrap(),
        49160
    );
    let args = f.run_args();
    let value = |flag: &str| -> Vec<String> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].clone())
            .collect()
    };
    assert_eq!(value("-p"), ["127.0.0.1::8080"]);
    assert_eq!(value("--entrypoint"), ["/usr/bin/node"]);
    assert_eq!(value("--user"), [identity().docker_user()]);
    assert_eq!(
        &args[args.len() - 2..],
        [image().as_str(), "/run/pithos-browser/gateway.mjs"]
    );
    for flag in [
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--pids-limit=64",
        "--memory=128m",
    ] {
        assert!(args.iter().any(|a| a == flag), "{flag}");
    }
    for forbidden in [
        "--privileged",
        "docker.sock",
        "/workspace",
        "/home/pi",
        "--cap-add",
        "--network-alias",
    ] {
        assert!(!args.iter().any(|a| a.contains(forbidden)), "{forbidden}");
    }
    assert!(value("--mount")[0].ends_with("target=/run/pithos-browser/gateway.mjs,readonly"));
    docker.reconcile_resources(&mut manifest).unwrap();
    assert!(manifest.is_settled());
    assert_eq!(f.live(), 0);
    assert_eq!(f.mutations().last().map(String::as_str), Some("network rm"));
}

#[test]
fn gateway_needs_the_bundled_script_and_a_loopback_port() {
    let f = Fixture::new();
    let script = gateway_script(&f, b"console.log('not ours')");
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    assert!(start_gateway(&mut docker, &mut manifest, &script).is_err());
    assert!(!f.mutations().contains(&"run -d".to_string()));
    docker.reconcile_resources(&mut manifest).unwrap();

    let f = Fixture::new();
    f.set("gateway-public");
    let script = gateway_script(&f, bundled_gateway());
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    assert!(start_gateway(&mut docker, &mut manifest, &script).is_err());
    docker.reconcile_resources(&mut manifest).unwrap();
    assert!(manifest.is_settled());
    assert_eq!(f.live(), 0);
}

#[test]
fn tampered_gateway_is_quarantined_never_removed() {
    let f = Fixture::new();
    f.set("tampered-browser");
    let script = gateway_script(&f, bundled_gateway());
    let mut docker = f.docker();
    let mut manifest = f.manifest();
    assert!(start_gateway(&mut docker, &mut manifest, &script).is_err());
    assert!(docker.reconcile_resources(&mut manifest).is_err());
    assert!(!manifest.is_settled());
    assert!(!f.mutations().contains(&"container rm".to_string()));
}
