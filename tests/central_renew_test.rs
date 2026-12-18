#![cfg(all(feature = "server", target_os = "linux"))]
//! Public CLI coverage of valid-token quiet admission and next-idle authentication recovery.
//! Broker/provider endpoints are synthetic; the automatic signal guard always stays active.
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const ACCOUNT: &str = "abababababababababababababababababababababababababababababababab";
const HERDR_LAUNCH: [(&str, &str); 6] = [
    ("HERDR_ENV", "1"),
    ("HERDR_SOCKET_PATH", "/fixture/herdr.sock"),
    ("HERDR_PANE_ID", "w1:p1"),
    ("HERDR_TAB_ID", "w1:t1"),
    ("HERDR_WORKSPACE_ID", "w1"),
    ("HERDR_MACHINE", "local"),
];
#[derive(Default)]
struct Fake {
    requests: Vec<Value>,
    life_ms: i64,
    generation: u64,
    expires_at: i64,
    provider_requests: Vec<Value>,
    current_revoked: bool,
    reject_once: bool,
    pause_observe: bool,
    observe_pending: bool,
    token_failures: usize,
    usage_requests: usize,
    pause_usage: bool,
}
type Shared = Arc<Mutex<Fake>>;
fn identity() -> Value {
    json!({"account_uuid":"claude-account","organization_uuid":"claude-org"})
}
async fn accounts() -> Json<Value> {
    Json(
        json!([{"provider":"anthropic","account_id":ACCOUNT,"alias":"work","identity":identity(),"available":true}]),
    )
}
async fn usage(State(shared): State<Shared>) -> Json<Value> {
    shared.lock().unwrap().usage_requests += 1;
    while shared.lock().unwrap().pause_usage {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Json(json!({"data":null,"observed_at":null,"next_retry_at":0,"stale":true,"error":null}))
}
async fn token(State(shared): State<Shared>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let response = {
        let mut fake = shared.lock().unwrap();
        fake.requests.push(body);
        if fake.token_failures > 0 && fake.requests.last().unwrap()["previous_revision"].is_string()
        {
            fake.token_failures -= 1;
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":"synthetic failure"})),
            );
        }
        if fake.pause_observe && fake.requests.len() > 1 {
            fake.observe_pending = true;
        }
        let now = chrono::Utc::now().timestamp_millis();
        let revision = format!("revision-{}", fake.generation);
        let forced =
            fake.requests.last().unwrap()["previous_revision"].as_str() == Some(revision.as_str());
        if forced || fake.expires_at == 0 || fake.expires_at <= now {
            if fake.expires_at != 0 {
                fake.generation += 1;
            }
            fake.expires_at = now + fake.life_ms;
            fake.current_revoked = false;
        }
        json!({"provider":"anthropic","account_id":ACCOUNT,"user_id":"person","identity":identity(),
            "access_token":format!("token-{}",fake.generation),"expires_at":fake.expires_at,
            "scopes":["user:inference","user:profile"],"revision":format!("revision-{}",fake.generation),"generation":fake.generation})
    };
    loop {
        let paused = {
            let fake = shared.lock().unwrap();
            fake.observe_pending && fake.pause_observe
        };
        if !paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (StatusCode::OK, Json(response))
}
async fn provider(State(shared): State<Shared>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    let mut fake = shared.lock().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let current = format!("Bearer token-{}", fake.generation);
    let revoked = fake.current_revoked
        || headers.get("authorization").and_then(|h| h.to_str().ok()) != Some(current.as_str());
    let transient = std::mem::take(&mut fake.reject_once);
    let status = if revoked || transient || now >= fake.expires_at {
        StatusCode::UNAUTHORIZED
    } else {
        StatusCode::OK
    };
    let expires_at = fake.expires_at;
    fake.provider_requests.push(json!({
        "at":now,"status":status.as_u16(),"revoked":revoked,"expires_at":expires_at
    }));
    (status, Json(json!({"account_id":ACCOUNT})))
}
fn private_write(path: &Path, value: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, value).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}
const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import fcntl, json, os, select, signal, subprocess, sys, time, tty, urllib.error, urllib.request
from pathlib import Path
home=Path(os.environ['HOME'])
log=home/'claude.log'
first_launch=not log.exists()
mode=os.environ['FAKE_MODE']
if mode=='auth_typing': tty.setraw(0)
args=sys.argv[1:]
session_id='s'
skip_value=False
for index,arg in enumerate(args):
    if skip_value:
        skip_value=False
        continue
    if arg in ('--model','--settings','--system-prompt','--append-system-prompt'):
        skip_value=True
        continue
    if arg=='--': break
    if arg in ('--resume','-r','--session-id') and index+1<len(args) and not args[index+1].startswith('-'):
        session_id=args[index+1]
    elif arg.startswith(('--resume=','--session-id=')):
        session_id=arg.split('=',1)[1]
settings=json.load(open(args[args.index('--settings')+1]))
run=Path(os.environ['CLAUDECTL_SERVER_RUN'])
with log.open('a') as out:
    terminal_env={key:value for key,value in os.environ.items() if key.startswith(('HERDR_', 'HC_'))}
    out.write(json.dumps({'token':os.environ['CLAUDE_CODE_OAUTH_TOKEN'],'args':args,'settings':settings,'run':str(run),'session':json.load(open(run/'session.json')),'pid':os.getpid(),'tty':os.isatty(0),'foreground':not os.isatty(0) or os.tcgetpgrp(0)==os.getpgrp(),'terminal_env':terminal_env})+'\n')
if mode=='auth_resume_fails' and not first_launch: sys.exit(7)
if mode=='one_shot':
    (home/'ready').touch()
    deadline=time.monotonic()+5
    while not (home/'release').exists() and time.monotonic()<deadline: time.sleep(.02)
    sys.exit(23)
def term(*_):
    global session_id
    if mode=='resume_on_term' and first_launch:
        session_id=(home/'late-session').read_text().strip()
        hook('SessionStart'); hook('Stop')
        (home/'late-session-observed').write_text(session_id)
    if mode=='exit_race' and first_launch:
        admission=(run/'restart.lock').open('r+')
        fcntl.flock(admission,fcntl.LOCK_EX)
        ended=int((home/'exit-at').read_text())
        with (run/'events').open('a') as out:
            out.write(json.dumps({'at':ended,'event':'SessionEnd','session_id':'s'})+'\n'+'broken record\n')
        if os.fork()==0:
            signal.signal(signal.SIGTERM,signal.SIG_DFL)
            time.sleep(.25)
            os._exit(0)
        sys.exit(23)
    if mode=='ignore_term' and first_launch:
        (home/'term-received').touch()
        return
    (home/'terminated').touch()
    sys.exit(143)
signal.signal(signal.SIGTERM,term)
command=settings['hooks']['Stop'][0]['hooks'][0]['command']
def hook(event, background=False, **details):
    transcript=home/(session_id+'.jsonl')
    if transcript.exists(): details['transcript_path']=str(transcript)
    relay_fixture=mode in ('hc_renewal','herdr_renewal')
    active_command=settings['hooks'][event][0]['hooks'][0]['command'] if relay_fixture else command
    subprocess.run(['/bin/sh','-c',active_command],input=json.dumps({'hook_event_name':event,'session_id':session_id,**details}).encode(),check=True,capture_output=relay_fixture,preexec_fn=os.setpgrp if background else None)
def provider_status():
    request=urllib.request.Request(os.environ['FAKE_PROVIDER_URL'],headers={'Authorization':'Bearer '+os.environ['CLAUDE_CODE_OAUTH_TOKEN']})
    try:
        with urllib.request.urlopen(request,timeout=2) as response: return response.status
    except urllib.error.HTTPError as error: return error.code
recovery_rows=home/'cron-recovery-rows.json'
if not first_launch and recovery_rows.is_file():
    prompt=args[args.index('--')+1]
    rows=[{'type':'user','sessionId':session_id,'message':{'content':prompt}}]
    rows.extend(json.loads(recovery_rows.read_text()))
    with (home/(session_id+'.jsonl')).open('a') as transcript:
        for row in rows: transcript.write(json.dumps(row)+'\n')
if mode != 'no_hooks':
    hook('SessionStart'); hook('UserPromptSubmit')
    if mode=='hc_renewal': hook('Notification', notification_type='permission_prompt')
    auth_mid_turn_failure = mode == 'auth_mid_turn' and first_launch or mode in ('auth_mid_turn_repeat', 'auth_mid_turn_reset')
    if (mode != 'busy' or not first_launch) and not auth_mid_turn_failure: hook('Stop')
    if mode == 'auth_mid_turn_reset' and not first_launch: hook('Stop'); hook('UserPromptSubmit')
    if auth_mid_turn_failure:
        hook('StopFailure', error='authentication_failed')
if mode=='hc_renewal': hook('Notification', background=True, notification_type='idle_prompt')
task=None
if mode=='task' and first_launch:
    folder=Path(os.environ['TMPDIR'])/('claude-'+str(os.getuid()))/'project/tasks'
    folder.mkdir(parents=True)
    with (folder/'task.output').open('w') as out:
        task=subprocess.Popen([sys.executable,'-c',"import os,time; from pathlib import Path; h=Path(os.environ['HOME']); end=time.monotonic()+15\nwhile not (h/'release').exists() and not (h/'task-release').exists() and time.monotonic()<end:\n (h/'task-progress').write_text(str(time.monotonic())); time.sleep(.02)\n(h/'task-done').touch()"],stdout=out,stderr=out)
if mode=='hold' and first_launch:
    subprocess.run([os.environ['FAKE_WRAPPER_BIN'],'hold','start','--reason','FLT-553 synthetic step'],check=True)
if mode=='hook_error': (run/'hook-error').touch()
if mode=='damaged':
    with (run/'events').open('a') as out: out.write('broken record\n')
if mode=='extra': task=subprocess.Popen(['sleep','15'])
(home/'ready').touch()
deadline=time.monotonic()+(60 if os.isatty(0) or mode=='ignore_term' else 15)
prompted=False
probed=False
retried=False
became_idle=False
typed=0
hold_ended=False
session_switched=False
while not (home/'release').exists() and time.monotonic()<deadline:
    if first_launch and not session_switched and (home/'switch-session').exists():
        session_id=(home/'switch-session').read_text().strip()
        hook('SessionStart'); hook('Stop')
        session_switched=True
        (home/'session-switched').touch()
    if mode=='hold' and first_launch and not hold_ended and (home/'end-hold').exists():
        subprocess.run([os.environ['FAKE_WRAPPER_BIN'],'hold','end'],check=True)
        hold_ended=True
    if mode=='auth_typing' and select.select([0],[],[],0)[0]:
        typed+=len(os.read(0,4096))
        (home/'typed-progress.next').write_text(str(typed))
        os.replace(home/'typed-progress.next',home/'typed-progress')
    if mode in ('auth_recovery','auth_prompt','auth_resume_fails','auth_typing','auth_revoked','auth_expired','auth_login','resume_on_term','task','busy','hold') and (home/'provider-probe').exists() and not probed:
        status=provider_status()
        if mode!='busy' or not first_launch:
            details={'auth_revoked':'OAuth token revoked','auth_expired':'401 OAuth access token has expired','auth_login':'Please run /login'}.get(mode)
            hook('StopFailure',error='unknown' if details else 'authentication_failed',error_details=details) if status==401 else hook('Stop')
        probed=True
    if (home/'provider-retry').exists() and not retried:
        status=provider_status()
        hook('StopFailure',error='authentication_failed') if status==401 else hook('Stop')
        retried=True
    if (home/'become-idle').exists() and not became_idle:
        status=provider_status() if probed else 200
        hook('StopFailure',error='authentication_failed') if status==401 else hook('Stop')
        became_idle=True
    if mode=='busy' and first_launch and not became_idle:
        (home/'busy-progress').write_text(str(time.monotonic()))
    if (home/'submit').exists() and not prompted:
        hook('UserPromptSubmit'); prompted=True
    if (home/'turn-done').exists() and prompted:
        hook('Stop'); prompted=False; (home/'submit').unlink(missing_ok=True)
    time.sleep(.02)
if task is not None:
    if mode=='extra': task.terminate()
    task.wait(timeout=3)
if mode not in ['no_hooks','hook_error','damaged']: hook('SessionEnd')
sys.exit(23)
"#;

fn read_launch_log(path: &Path) -> Vec<Value> {
    // The poll can see the final record before the child appends its newline.
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .split_inclusive('\n')
        .take_while(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn launch_log_poll_waits_for_a_complete_line() {
    use std::io::Write;

    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("claude.log");
    std::fs::write(&path, b"{\"pid\":1}\n{\"pid\":2").unwrap();
    assert_eq!(read_launch_log(&path), vec![json!({"pid": 1})]);

    let mut writer = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writer.write_all(b"}").unwrap();
    assert_eq!(read_launch_log(&path), vec![json!({"pid": 1})]);

    writer.write_all(b"\n").unwrap();
    assert_eq!(
        read_launch_log(&path),
        vec![json!({"pid": 1}), json!({"pid": 2})]
    );
}

struct Fixture {
    home: tempfile::TempDir,
    state: Shared,
    mode: String,
    child: Option<Child>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    server: Option<std::thread::JoinHandle<()>>,
}
impl Fixture {
    fn start(mode: &str, life_ms: i64, tty: bool) -> Self {
        Self::with_args(
            mode,
            life_ms,
            tty,
            if tty {
                &["--model", "opus"]
            } else {
                &["--model", "opus", "--resume", "s"]
            },
        )
    }
    fn with_args(mode: &str, life_ms: i64, tty: bool, args: &[&str]) -> Self {
        Self::with_restart_deadline(mode, life_ms, tty, args, Some("1"))
    }
    fn with_restart_deadline(
        mode: &str,
        life_ms: i64,
        tty: bool,
        args: &[&str],
        max_wait_secs: Option<&str>,
    ) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        if matches!(mode, "auth_crons" | "auth_mid_turn_crons") {
            let card = home.path().join("Code/.fleet/model-test/operator.md");
            private_write(
                &card,
                "operator_tab: model-test-tab\ncron_prompts: check.txt */5 * * * *\n",
            );
            private_write(
                &card.parent().unwrap().join("check.txt"),
                "Check the owned lanes.",
            );
        }
        let state = Arc::new(Mutex::new(Fake {
            life_ms,
            generation: 1,
            pause_usage: mode == "paused_usage",
            ..Default::default()
        }));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/v2/anthropic/accounts", get(accounts))
            .route("/v2/anthropic/usage", get(usage))
            .route("/v2/anthropic/token", post(token))
            .route("/synthetic/provider", get(provider))
            .with_state(state.clone());
        let (shutdown, done) = tokio::sync::oneshot::channel();
        let server = std::thread::spawn(move || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(async move {
                    axum::serve(tokio::net::TcpListener::from_std(listener).unwrap(), app)
                        .with_graceful_shutdown(async {
                            let _ = done.await;
                        })
                        .await
                        .unwrap();
                })
        });
        let root = home.path().join(".claudectl/server");
        private_write(
            &root.join("connection.json"),
            &json!({"server":origin,"user_id":"person","token_file":root.join("machine.json")})
                .to_string(),
        );
        private_write(&root.join("machine.json"), "\"synthetic-machine\"");
        let claude = home.path().join("claude");
        std::fs::write(&claude, FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_write(&root.join("qualified-host-config-builds.json"), &json!([{"sha256":claudectl::exec::sha256_file(&claude).unwrap(),"platform":"linux","qualified_at":"test","check":"supervised_host_config"}]).to_string());
        std::fs::create_dir(home.path().join("tmp")).unwrap();
        let binary = assert_cmd::cargo::cargo_bin("claudectl");
        let settings = r#"{"crossSessionInbound":"accept","isolatePeerMachines":true}"#;
        let mut command = if tty {
            let quote = |s: &Path| format!("'{}'", s.display().to_string().replace('\'', "'\\''"));
            let args = args
                .iter()
                .map(|arg| format!("'{}'", arg.replace('\'', "'\\''")))
                .collect::<Vec<_>>()
                .join(" ");
            let mut c = Command::new("/usr/bin/script");
            c.args([
                "-qec",
                &format!(
                    "{} server run work --claude {} -- --settings '{}' {}",
                    quote(&binary),
                    quote(&claude),
                    settings,
                    args
                ),
                "/dev/null",
            ]);
            c
        } else {
            let mut c = Command::new(&binary);
            c.args(["server", "run", "work", "--claude"])
                .arg(&claude)
                .arg("--")
                .args(["--settings", settings])
                .args(args);
            c
        };
        if matches!(
            mode,
            "auth_prompt" | "auth_mid_turn" | "auth_mid_turn_repeat" | "auth_mid_turn_reset"
        ) {
            command.args(["--", "synthetic original task that must not be replayed"]);
        }
        if mode == "one_shot" {
            command.args(["-p", "synthetic one-shot prompt"]);
        }
        command
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("TERM", "xterm")
            .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env("CLAUDECTL_TEST_RENEW_FAST", "1")
            .env("TMPDIR", home.path().join("tmp"))
            .env(
                "FAKE_MODE",
                if matches!(mode, "paused_usage" | "auth_crons" | "auth_mid_turn_crons") {
                    if mode == "auth_mid_turn_crons" {
                        "auth_mid_turn"
                    } else {
                        "auth_recovery"
                    }
                } else {
                    mode
                },
            )
            .env("FAKE_PROVIDER_URL", format!("{origin}/synthetic/provider"))
            .env("FAKE_WRAPPER_BIN", binary)
            .stdin(if mode == "auth_typing" {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(seconds) = max_wait_secs {
            command.env("CLAUDECTL_RESTART_MAX_WAIT_SECS", seconds);
        }
        if mode == "task_grace" {
            command
                .env("FAKE_MODE", "task")
                .env("CLAUDECTL_AUTH_RECOVERY_BGTASK_GRACE_SECS", "1");
        }
        if matches!(mode, "auth_crons" | "auth_mid_turn_crons") {
            command
                .env("HERDR_TAB_ID", "model-test-tab")
                .env("TZ", "UTC");
        }
        if mode == "herdr_renewal" {
            command.envs(HERDR_LAUNCH);
        }
        if matches!(mode, "hc_renewal" | "herdr_renewal") {
            let socket = home.path().join("hc.sock");
            // Leave the socket file in place, as hc does for a live terminal.
            let _ = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            command
                .env("HC_TERMINAL_ID", "t39q")
                .env("HC_SCOPE", "fixture")
                .env("HC_TERMINAL_SOCKET", socket);
        }
        let child = command.spawn().unwrap();
        Self {
            home,
            state,
            mode: mode.into(),
            child: Some(child),
            shutdown: Some(shutdown),
            server: Some(server),
        }
    }
    fn run(&self) -> Value {
        serde_json::from_str(
            std::fs::read_to_string(self.home.path().join("claude.log"))
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap()
    }
    fn runs(&self) -> Vec<Value> {
        read_launch_log(&self.home.path().join("claude.log"))
    }
    fn revoke(&self) {
        let mut fake = self.state.lock().unwrap();
        fake.generation += 1;
        fake.expires_at = chrono::Utc::now().timestamp_millis() + fake.life_ms;
    }
    fn switch_session(&self, session: &str) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !self.home.path().join("ready").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(self.home.path().join("ready").exists());
        std::fs::write(self.home.path().join("switch-session"), session).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while !self.home.path().join("session-switched").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(self.home.path().join("session-switched").exists());
    }
    fn recover_after_switch(&mut self, session: &str) -> Vec<Value> {
        self.switch_session(session);
        self.revoke();
        std::fs::write(self.home.path().join("provider-probe"), "").unwrap();
        let runs = self.wait_recovered();
        std::fs::write(self.home.path().join("release"), "").unwrap();
        let output = self.child.take().unwrap().wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(23));
        runs
    }
    fn wait_recovered(&self) -> Vec<Value> {
        let wait = if self.run()["tty"] == true { 30 } else { 4 };
        let end = Instant::now() + Duration::from_secs(wait);
        while Instant::now() < end {
            let runs = self.runs();
            if runs.len() >= 2 {
                return runs;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "the child did not automatically resume; last restart status: {}",
            std::fs::read_to_string(self.directory().join("restart-status.json"))
                .unwrap_or_default()
        );
    }
    fn finish_recovered(&mut self) -> Output {
        std::fs::write(self.home.path().join("release"), "").unwrap();
        let output = self.child.take().unwrap().wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(23));
        let runs = self.runs();
        assert_eq!(
            runs.len(),
            2,
            "the old failure observation must not restart twice"
        );
        assert_ne!(runs[0]["pid"], runs[1]["pid"]);
        assert_eq!(runs[1]["token"], "token-2");
        assert_eq!(runs[1]["run"], runs[0]["run"]);
        assert_eq!(runs[1]["session"]["account_id"], ACCOUNT);
        let args = runs[1]["args"].as_array().unwrap();
        let resume = args.iter().position(|arg| arg == "--resume").unwrap();
        assert_eq!(args[resume + 1], "s");
        assert!(
            self.state
                .lock()
                .unwrap()
                .requests
                .iter()
                .all(|r| r["account_id"] == ACCOUNT)
        );
        output
    }
    fn directory(&self) -> PathBuf {
        PathBuf::from(self.run()["run"].as_str().unwrap())
    }
    fn wait(&mut self, reason: &str, stage: &str) -> Value {
        let end = Instant::now() + Duration::from_secs(7);
        while Instant::now() < end {
            if self.home.path().join("ready").exists() {
                let file = self.directory().join("restart-status.json");
                if let Ok(bytes) = std::fs::read(file)
                    && let Ok(status) = serde_json::from_slice::<Value>(&bytes)
                    && status["reason"] == reason
                    && status["stage"] == stage
                    && (matches!(self.mode.as_str(), "no_hooks" | "hook_error" | "damaged")
                        || status["session_id"] == "s")
                {
                    return status;
                }
            }
            if self.child.as_mut().unwrap().try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("no {reason}/{stage} status; child exited or admission stalled");
    }
    fn journal(&self) -> Vec<Value> {
        std::fs::read_to_string(
            self.home
                .path()
                .join(".claudectl/server/restart-decisions.jsonl"),
        )
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
    }
    fn finish(&mut self) -> Output {
        std::fs::write(self.home.path().join("release"), "").unwrap();
        let output = self.child.take().unwrap().wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(23),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!self.home.path().join("terminated").exists());
        assert_eq!(
            std::fs::read_to_string(self.home.path().join("claude.log"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(self.run()["token"], "token-1");
        assert!(
            self.state.lock().unwrap().requests.iter().skip(1)
                .all(|request| request["observe"] == true && request["previous_revision"].is_null()),
            "busy sessions may observe the server but must not force-refresh a live token"
        );
        assert!(
            !self
                .home
                .path()
                .join(".claudectl/server/failovers.jsonl")
                .exists()
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains("resuming session"));
        output
    }
}

#[test]
fn claw_auth_recovery_keeps_fable_after_launching_on_opus() {
    // Synthetic replay of the owner-reported Claw 91cb5a5d model chronology.
    const LIVE: &str = "91cb5a5d";
    let mut f = Fixture::with_args(
        "auth_recovery",
        600_000,
        false,
        &["--model", "claude-opus-5-5", "--resume", LIVE],
    );
    private_write(
        &f.home.path().join(format!("{LIVE}.jsonl")),
        &[
            json!({"type":"assistant","sessionId":LIVE,"timestamp":"2026-11-13T23:30:00Z","message":{"role":"assistant","model":"claude-opus-5-5","content":[]}}),
            json!({"type":"assistant","sessionId":LIVE,"timestamp":"2026-11-13T23:37:00Z","message":{"role":"assistant","model":"claude-fable-5-1","content":[]}}),
            json!({"type":"assistant","sessionId":LIVE,"timestamp":"2026-11-14T03:20:00Z","message":{"role":"assistant","model":"claude-fable-5-1","content":[]}}),
            json!({"type":"user","sessionId":LIVE,"message":{"role":"user","model":"claude-opus-5-5","content":"synthetic later user turn"}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    );
    let runs = f.recover_after_switch(LIVE);
    let args = runs[1]["args"].as_array().unwrap();
    let resume = args.iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(args[resume + 1], LIVE);
    let model = args.iter().position(|arg| arg == "--model").unwrap();
    assert_eq!(
        args[model + 1],
        "claude-fable-5-1",
        "auth recovery must keep the last assistant model after /model, not the launch model"
    );
}

#[test]
fn auth_recovery_keeps_the_main_model_despite_a_damaged_transcript_tail() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    let transcript = f.home.path().join("s.jsonl");
    let mut bytes = json!({"type":"assistant","message":{"model":"claude-fable-5-1"}})
        .to_string()
        .into_bytes();
    bytes.push(b'\n');
    bytes.extend_from_slice(
        json!({"type":"user","message":{"content":"noise".repeat(32_768)}})
            .to_string()
            .as_bytes(),
    );
    bytes.extend_from_slice(b"\n\xff\n");
    bytes.extend_from_slice(
        json!({"type":"assistant","isSidechain":true,"message":{"model":"claude-opus-5-5"}})
            .to_string()
            .as_bytes(),
    );
    std::fs::write(transcript, bytes).unwrap();
    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    let model = args.iter().position(|arg| arg == "--model").unwrap();
    assert_eq!(args[model + 1], "claude-fable-5-1");
}

#[test]
fn auth_recovery_mid_turn_renews_with_a_delimited_continuation_prompt() {
    let mut f = Fixture::with_args(
        "auth_mid_turn",
        600_000,
        false,
        &["--model", "opus", "--allowedTools", "Bash"],
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    while !f.home.path().join("ready").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.home.path().join("ready").exists());
    f.revoke();
    let runs = f.wait_recovered();
    let args = runs[1]["args"].as_array().unwrap();
    let resume = args.iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(args[resume + 1], "s");
    let delimiter = args.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(args[delimiter + 1], "Continue the previous request.");
    assert!(
        !args
            .iter()
            .any(|arg| arg == "synthetic original task that must not be replayed")
    );
    f.finish_recovered();
}

#[test]
fn auth_recovery_mid_turn_renews_card_crons_with_one_continuation_prompt() {
    let mut f = Fixture::with_args(
        "auth_mid_turn_crons",
        600_000,
        false,
        &["--model", "opus", "--allowedTools", "Bash"],
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    while !f.home.path().join("ready").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.home.path().join("ready").exists());
    f.revoke();
    let runs = f.wait_recovered();
    let args = runs[1]["args"].as_array().unwrap();
    let delimiter = args.iter().position(|arg| arg == "--").unwrap();
    let prompt = args[delimiter + 1].as_str().unwrap();
    assert!(prompt.ends_with("Continue the previous request."));
    assert_eq!(args.iter().filter(|arg| *arg == "--").count(), 1);
    assert!(!prompt.contains("Then stop: do no other work."));
    f.finish_recovered();
}

#[test]
fn repeated_auth_failure_does_not_receive_a_second_continuation_nudge() {
    let mut f = Fixture::with_args(
        "auth_mid_turn_repeat",
        600_000,
        false,
        &["--model", "opus", "--allowedTools", "Bash"],
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    while !f.home.path().join("ready").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.home.path().join("ready").exists());
    f.revoke();
    let first_restart = f.wait_recovered();
    assert_eq!(first_restart.len(), 2);
    f.revoke();
    let deadline = Instant::now() + Duration::from_secs(4);
    while f.runs().len() < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let runs = f.runs();
    assert_eq!(runs.len(), 3);
    let second_args = runs[1]["args"].as_array().unwrap();
    assert!(
        second_args
            .iter()
            .any(|arg| arg == "Continue the previous request.")
    );
    let third_args = runs[2]["args"].as_array().unwrap();
    assert!(
        !third_args
            .iter()
            .any(|arg| arg == "Continue the previous request.")
    );
    assert!(
        !third_args
            .iter()
            .any(|arg| arg == "synthetic original task that must not be replayed")
    );
    let continuations: Vec<_> = f
        .journal()
        .into_iter()
        .filter(|row| row["event"] == "continuation_sent" || row["event"] == "continuation_skipped")
        .collect();
    assert_eq!(continuations[0]["continuation"], "sent");
    assert_eq!(continuations[0]["reason"], "interrupted_turn");
    assert_eq!(continuations[1]["continuation"], "skipped");
    assert_eq!(continuations[1]["reason"], "repeat_auth_failure_cap");
    std::fs::write(f.home.path().join("release"), "").unwrap();
    let output = f.child.take().unwrap().wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(23));
}

#[test]
fn a_successful_stop_resets_the_auth_continuation_cap() {
    let mut f = Fixture::with_args(
        "auth_mid_turn_reset",
        600_000,
        false,
        &["--model", "opus", "--allowedTools", "Bash"],
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    while !f.home.path().join("ready").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.home.path().join("ready").exists());
    f.revoke();
    assert_eq!(f.wait_recovered().len(), 2);
    f.revoke();
    let deadline = Instant::now() + Duration::from_secs(4);
    while f.runs().len() < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let runs = f.runs();
    assert_eq!(runs.len(), 3);
    let third_args = runs[2]["args"].as_array().unwrap();
    assert!(
        third_args
            .iter()
            .any(|arg| arg == "Continue the previous request.")
    );
    let continuations: Vec<_> = f
        .journal()
        .into_iter()
        .filter(|row| row["event"] == "continuation_sent" || row["event"] == "continuation_skipped")
        .collect();
    assert_eq!(continuations.len(), 2);
    assert!(
        continuations
            .iter()
            .all(|row| row["event"] == "continuation_sent" && row["reason"] == "interrupted_turn")
    );
    std::fs::write(f.home.path().join("release"), "").unwrap();
    let output = f.child.take().unwrap().wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(23));
}

#[test]
fn a_late_session_end_does_not_replace_the_live_model_location() {
    use std::io::Write;
    let mut f = Fixture::start("idle", 1_500, false);
    f.wait("quiet_window", "warn");
    f.state.lock().unwrap().life_ms = 600_000;
    private_write(
        &f.home.path().join("s.jsonl"),
        &json!({"type":"assistant","message":{"model":"claude-fable-5-1"}}).to_string(),
    );
    f.switch_session("s");
    let command = f.run()["settings"]["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut hook = Command::new("/bin/sh")
        .args(["-c", &command])
        .env_clear()
        .env("HOME", f.home.path())
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(
            json!({"hook_event_name":"SessionEnd","session_id":"old-session","transcript_path":f.home.path().join("old-session.jsonl")})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let runs = f.wait_recovered();
    let args = runs[1]["args"].as_array().unwrap();
    let model = args.iter().position(|arg| arg == "--model").unwrap();
    assert_eq!(args[model + 1], "claude-fable-5-1");
    f.finish_recovered();
}

#[test]
fn cron_recovery_keeps_the_live_model_without_a_launch_model() {
    let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
    private_write(
        &f.home.path().join("s.jsonl"),
        &json!({"type":"assistant","message":{"model":"claude-fable-5-1"}}).to_string(),
    );
    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    let model = args.iter().position(|arg| arg == "--model").unwrap();
    assert_eq!(args[model + 1], "claude-fable-5-1");
    let delimiter = args.iter().position(|arg| arg == "--").unwrap();
    assert!(model < delimiter);
    assert!(args[delimiter + 1].as_str().unwrap().contains("CronCreate"));
}

#[test]
fn cron_recovery_runs_only_the_stale_check_after_inventory_readback() {
    let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
    let card = f.home.path().join("Code/.fleet/model-test/operator.md");
    let check = card.parent().unwrap().join("check.txt");
    let deep_dive = card.parent().unwrap().join("deep-dive.txt");
    private_write(
        &card,
        "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\ncron_prompts: check.txt */5 * * * *; deep-dive.txt 37 7 * * *\n",
    );
    private_write(&deep_dive, "Perform the daily deep dive.");
    let state = f
        .home
        .path()
        .join(".local/state/fleet/op-check-model-test.json");
    private_write(&state, "{}");
    std::fs::File::open(&state)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
        .unwrap();
    private_write(
        &f.home.path().join("s.jsonl"),
        &json!({"type":"assistant","message":{"model":"claude-fable-5-1"}}).to_string(),
    );

    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    let delimiter = args.iter().position(|arg| arg == "--").unwrap();
    let prompt = args[delimiter + 1].as_str().unwrap();
    let instruction = "Run the stale check prompt once:";
    let run_check = prompt
        .find(instruction)
        .unwrap_or_else(|| panic!("stale check must run once; generated recovery: {prompt}"));
    let readback = prompt
        .find("Run CronList again after all creations.")
        .unwrap();
    assert!(run_check > readback);
    assert_eq!(prompt.matches(instruction).count(), 1);
    assert!(prompt.contains(&format!("check file: {}\n", check.display())));
    assert!(prompt.contains(&format!("staleness source: {}\n", state.display())));
    assert!(!prompt.contains(&format!("check file: {}\n", deep_dive.display())));
    assert!(
        prompt.contains(
            "Do not run any saved job's prompt other than the stale checks listed above."
        )
    );
    assert!(prompt.contains("Do not create duplicate jobs."));
    let resume = args.iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(args[resume + 1], "s");
    let model = args.iter().position(|arg| arg == "--model").unwrap();
    assert_eq!(args[model + 1], "claude-fable-5-1");
}

#[test]
fn cron_recovery_catches_a_missed_check_with_a_young_checkpoint() {
    use chrono::Timelike;

    let instruction = "Run the stale check prompt once:";
    for (checkpoint_age, expected_runs) in [(1_520, 1), (60, 0)] {
        let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
        let started_at = std::time::SystemTime::now();
        // Shift the guide's :19/:49 schedule to keep the last fire about two minutes back.
        let last_fire =
            chrono::DateTime::<chrono::Utc>::from(started_at - Duration::from_secs(120)).minute();
        let other_fire = (last_fire + 30) % 60;
        let card = f.home.path().join("Code/.fleet/model-test/operator.md");
        let check = card.parent().unwrap().join("whip.txt");
        private_write(&check, "Check the guide's lanes.");
        private_write(
            &card.parent().unwrap().join("deep-dive.txt"),
            "Run the daily deep dive.",
        );
        private_write(
            &card,
            &format!(
                "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\n\
                 cron_check_prompt: whip.txt\n\
                 cron_prompts: whip.txt {last_fire},{other_fire} * * * *; deep-dive.txt 37 7 * * *\n"
            ),
        );
        let state = f
            .home
            .path()
            .join(".local/state/fleet/op-check-model-test.json");
        private_write(&state, "{}");
        std::fs::File::open(&state)
            .unwrap()
            .set_modified(started_at - Duration::from_secs(checkpoint_age))
            .unwrap();

        let runs = f.recover_after_switch("s");
        let args = runs[1]["args"].as_array().unwrap();
        let delimiter = args.iter().position(|arg| arg == "--").unwrap();
        let prompt = args[delimiter + 1].as_str().unwrap();
        assert!(prompt.contains("check period: 1800 seconds\n"));
        assert_eq!(
            prompt.matches(instruction).count(),
            expected_runs,
            "{prompt}"
        );
        if let Some(check_run) = prompt.find(instruction) {
            assert!(
                check_run
                    > prompt
                        .find("Run CronList again after all creations.")
                        .unwrap()
            );
            assert!(prompt.contains(&format!("{instruction} {}\n", check.display())));
            assert!(prompt.contains("at or after the missed check fire above"));
        }
        assert!(prompt.contains("Do not create duplicate jobs."));
    }
}

#[test]
fn cron_recovery_requires_a_fresh_direct_list_after_code_mode() {
    // The guide's async REPL receipt and the virtual list it dispatched.
    let captured: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/flt1420-guide-codemode.json")).unwrap();
    let repl = json!({
        "type": "assistant", "sessionId": "s", "uuid": "repl-assistant",
        "message": {"content": [{
            "type": "tool_use", "name": "REPL", "id": "repl-list",
            "input": {"code": "console.log(await tools.CronList({}));"}
        }]}
    });
    let repl_result = json!({
        "type": "user", "sessionId": "s", "sourceToolAssistantUUID": "repl-assistant",
        "message": {"content": [{
            "type": "tool_result", "tool_use_id": "repl-list",
            "content": [{"type": "text", "text": "Redacted CronList output"}]
        }]}
    });
    let list = json!({
        "type": "assistant", "sessionId": "s", "uuid": "list-assistant",
        "message": {"content": [{"type": "tool_use", "name": "CronList", "id": "direct-list"}]}
    });
    let list_result = json!({
        "type": "user", "sessionId": "s", "sourceToolAssistantUUID": "list-assistant",
        "message": {"content": [{"type": "tool_result", "tool_use_id": "direct-list"}]},
        "toolUseResult": {"jobs": [{
            "id": "check-id", "cron": "*/5 * * * *", "prompt": "Check the owned lanes.",
            "recurring": true, "durable": false
        }]}
    });
    let delete = json!({
        "type": "assistant", "sessionId": "s", "uuid": "delete-assistant",
        "message": {"content": [{"type": "tool_use", "name": "CronDelete", "id": "direct-delete"}]}
    });
    let mut virtual_result = list_result.clone();
    virtual_result["sourceToolAssistantUUID"] = "guide-list-assistant".into();
    virtual_result["message"]["content"][0]["tool_use_id"] = "guide-list".into();
    virtual_result["isVirtual"] = true.into();
    let captured_rows: Vec<_> = captured.iter().collect();
    let mut captured_with_virtual_jobs = captured_rows.clone();
    captured_with_virtual_jobs.push(&virtual_result);
    let mut captured_with_overlapping_direct_list = captured_rows.clone();
    captured_with_overlapping_direct_list.extend([&list, &list_result]);
    let unverified = "cron recovery unverified: verifier cannot read Code Mode";
    let cases = [
        (captured_rows, unverified),
        (captured_with_virtual_jobs, unverified),
        (captured_with_overlapping_direct_list, unverified),
        (
            vec![&repl, &repl_result, &captured[2], &virtual_result],
            unverified,
        ),
        (vec![&repl, &repl_result], unverified),
        (vec![&repl, &list, &list_result, &repl_result], unverified),
        (vec![&list, &list_result, &repl, &repl_result], unverified),
        (
            vec![&repl, &repl_result, &list, &list_result],
            "crons intact: 1 jobs",
        ),
        (
            vec![&repl, &repl_result, &list, &list_result, &delete],
            "cron recovery unverified: no post-restart CronList",
        ),
    ];
    for (rows, expected) in cases {
        let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
        private_write(
            &f.home.path().join("cron-recovery-rows.json"),
            &serde_json::to_string(&rows).unwrap(),
        );
        f.recover_after_switch("s");
        let path = f.home.path().join(".claudectl/server/cron-recovery.jsonl");
        let log = std::fs::read_to_string(path).unwrap();
        let row: Value = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(row["message"], expected);
    }
}

#[test]
fn cron_recovery_does_not_run_a_fresh_check() {
    use chrono::Timelike;

    let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
    let started_at = std::time::SystemTime::now();
    let last_fire = chrono::DateTime::<chrono::Utc>::from(started_at - Duration::from_secs(120));
    let offset = last_fire.minute() % 5;
    let card = f.home.path().join("Code/.fleet/model-test/operator.md");
    let check = card.parent().unwrap().join("check.txt");
    private_write(
        &card,
        &format!(
            "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\n\
             cron_prompts: check.txt {offset}-59/5 * * * *; deep-dive.txt 37 7 * * *\n"
        ),
    );
    private_write(
        &card.parent().unwrap().join("deep-dive.txt"),
        "Perform the daily deep dive.",
    );
    let state = f
        .home
        .path()
        .join(".local/state/fleet/op-check-model-test.json");
    private_write(&state, "{}");
    std::fs::File::open(&state)
        .unwrap()
        .set_modified(started_at - Duration::from_secs(60))
        .unwrap();
    private_write(
        &f.home.path().join("s.jsonl"),
        &json!({"type":"assistant","message":{"model":"claude-fable-5-1"}}).to_string(),
    );

    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    let delimiter = args.iter().position(|arg| arg == "--").unwrap();
    let prompt = args[delimiter + 1].as_str().unwrap();
    assert!(prompt.contains(&format!("check file: {}\n", check.display())));
    assert!(prompt.contains(&format!("staleness source: {}\n", state.display())));
    assert!(prompt.contains("check period: 300 seconds\n"));
    assert!(!prompt.contains("Run the stale check prompt once:"));
    assert!(prompt.contains("Do not replay missed fires or run any saved job's prompt"));
    assert!(prompt.contains("Do not create duplicate jobs."));
    let resume = args.iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(args[resume + 1], "s");
    let model = args.iter().position(|arg| arg == "--model").unwrap();
    assert_eq!(args[model + 1], "claude-fable-5-1");
}

#[test]
fn cron_recovery_uses_the_saved_check_schedule_instead_of_card_cadence() {
    use chrono::Timelike;

    for (age_seconds, should_run) in [(1200, false), (2400, true)] {
        let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
        let started_at = std::time::SystemTime::now();
        let last_fire =
            chrono::DateTime::<chrono::Utc>::from(started_at - Duration::from_secs(21 * 60))
                .minute();
        let other_fire = (last_fire + 30) % 60;
        let card = f.home.path().join("Code/.fleet/model-test/operator.md");
        private_write(
            &card,
            &format!(
                "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name=model-test\n\
                 cadence: check every 15 minutes\ncron_prompts: check.txt {last_fire},{other_fire} * * * *\n"
            ),
        );
        let state = f
            .home
            .path()
            .join(".local/state/fleet/op-check-model-test.json");
        private_write(&state, "{}");
        std::fs::File::open(&state)
            .unwrap()
            .set_modified(started_at - Duration::from_secs(age_seconds))
            .unwrap();

        let runs = f.recover_after_switch("s");
        let args = runs[1]["args"].as_array().unwrap();
        let delimiter = args.iter().position(|arg| arg == "--").unwrap();
        let prompt = args[delimiter + 1].as_str().unwrap();
        assert!(prompt.contains("check period: 1800 seconds\n"));
        assert_eq!(
            prompt.contains("Run the stale check prompt once:"),
            should_run
        );
    }
}

#[test]
fn cron_recovery_restores_jobs_without_running_an_unproven_check() {
    for evidence in ["missing", "future", "directory"] {
        let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
        let card = f.home.path().join("Code/.fleet/model-test/operator.md");
        private_write(
            &card,
            "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\ncron_prompts: check.txt */5 * * * *\n",
        );
        let state = f
            .home
            .path()
            .join(".local/state/fleet/op-check-model-test.json");
        if evidence == "future" {
            private_write(&state, "{}");
            std::fs::File::open(&state)
                .unwrap()
                .set_modified(std::time::SystemTime::now() + Duration::from_secs(600))
                .unwrap();
        } else if evidence == "directory" {
            std::fs::create_dir_all(&state).unwrap();
            std::fs::File::open(&state)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
                .unwrap();
        }

        let runs = f.recover_after_switch("s");
        let args = runs[1]["args"].as_array().unwrap();
        let delimiter = args.iter().position(|arg| arg == "--").unwrap();
        let prompt = args[delimiter + 1].as_str().unwrap();
        assert!(
            !prompt.contains("Run the stale check prompt once:"),
            "{evidence}: {prompt}"
        );
        assert!(prompt.contains("Check catch-up unavailable"));
        assert!(prompt.contains("Create only missing jobs with CronCreate"));
        assert!(prompt.contains("Do not replay missed fires or run any saved job's prompt"));
    }
}

#[test]
fn cron_recovery_requests_a_shared_stale_check_only_once() {
    let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
    let card = f.home.path().join("Code/.fleet/model-test/operator.md");
    let check = card.parent().unwrap().join("check.txt");
    private_write(
        &card,
        "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\ncron_prompts: check.txt */5 * * * *\n",
    );
    private_write(
        &f.home.path().join("Code/.fleet/shared/operator.md"),
        &format!(
            "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\ncron_prompts: '{}' */5 * * * *\n",
            check.display(),
        ),
    );
    let state = f
        .home
        .path()
        .join(".local/state/fleet/op-check-model-test.json");
    private_write(&state, "{}");
    std::fs::File::open(&state)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
        .unwrap();

    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    let delimiter = args.iter().position(|arg| arg == "--").unwrap();
    let prompt = args[delimiter + 1].as_str().unwrap();
    assert_eq!(
        prompt.matches("Run the stale check prompt once:").count(),
        1
    );
    assert_eq!(
        prompt
            .lines()
            .filter(|line| line.starts_with("file: "))
            .count(),
        1
    );
    assert!(prompt.contains("A shared file and schedule uses the same ID"));
    assert!(prompt.contains("Do not create duplicate jobs."));
}

#[test]
fn cron_recovery_does_not_treat_non_check_first_jobs_as_checks() {
    for file in ["cron-deepdive.txt", "cron-watch.txt", "cron-prsweep.txt"] {
        let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
        let card = f.home.path().join("Code/.fleet/model-test/operator.md");
        private_write(
            &card,
            &format!(
                "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\ncron_prompts: {file} 47 */4 * * *\n",
            ),
        );
        private_write(
            &card.parent().unwrap().join(file),
            "Perform the saved work.",
        );
        let state = f
            .home
            .path()
            .join(".local/state/fleet/op-check-model-test.json");
        private_write(&state, "{}");
        std::fs::File::open(&state)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(5 * 3600))
            .unwrap();

        let runs = f.recover_after_switch("s");
        let args = runs[1]["args"].as_array().unwrap();
        let delimiter = args.iter().position(|arg| arg == "--").unwrap();
        let prompt = args[delimiter + 1].as_str().unwrap();
        assert!(
            !prompt.contains("Run the stale check prompt once:"),
            "{file}: {prompt}"
        );
        assert!(prompt.contains("Check catch-up unavailable"));
        assert!(prompt.contains("Create only missing jobs with CronCreate"));
        assert!(prompt.contains("Do not replay missed fires or run any saved job's prompt"));
    }
}

#[test]
fn cron_recovery_runs_only_a_uniquely_marked_saved_check() {
    for (kind, should_run) in [("saved", true), ("unlisted", false), ("ambiguous", false)] {
        let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
        let card = f.home.path().join("Code/.fleet/model-test/operator.md");
        let marker = if kind == "unlisted" {
            "not saved.txt"
        } else {
            "status check.txt"
        };
        let extra = if kind == "ambiguous" {
            "; 'status check.txt' */10 * * * *"
        } else {
            ""
        };
        private_write(
            &card,
            &format!(
                "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\ncron_check_prompt: '{marker}'\ncron_prompts: deep-dive.txt 47 */4 * * *; 'status check.txt' */5 * * * *{extra}\n",
            ),
        );
        private_write(
            &card.parent().unwrap().join("deep-dive.txt"),
            "Perform the daily deep dive.",
        );
        private_write(
            &card.parent().unwrap().join("status check.txt"),
            "Check the owned lanes.",
        );
        private_write(
            &card.parent().unwrap().join("not saved.txt"),
            "This is not a saved job.",
        );
        let state = f
            .home
            .path()
            .join(".local/state/fleet/op-check-model-test.json");
        private_write(&state, "{}");
        std::fs::File::open(&state)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
            .unwrap();

        let runs = f.recover_after_switch("s");
        let args = runs[1]["args"].as_array().unwrap();
        let delimiter = args.iter().position(|arg| arg == "--").unwrap();
        let prompt = args[delimiter + 1].as_str().unwrap();
        assert_eq!(
            prompt.contains("Run the stale check prompt once:"),
            should_run,
            "{kind}: {prompt}"
        );
        if should_run {
            assert!(prompt.contains(&format!(
                "check file: {}\n",
                card.parent().unwrap().join("status check.txt").display()
            )));
            assert!(prompt.contains("check period: 300 seconds\n"));
            assert!(prompt.contains(
                "Do not run any saved job's prompt other than the stale checks listed above."
            ));
        } else {
            assert!(prompt.contains("Check catch-up unavailable"));
            assert!(prompt.contains("Do not replay missed fires or run any saved job's prompt"));
        }
        assert!(!prompt.contains(&format!(
            "check file: {}\n",
            card.parent().unwrap().join("deep-dive.txt").display()
        )));
        assert!(!prompt.contains(&format!(
            "file: {}\n",
            card.parent().unwrap().join("not saved.txt").display()
        )));
    }
}

#[test]
fn cron_recovery_recognizes_the_cron_check_filename() {
    let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
    let card = f.home.path().join("Code/.fleet/model-test/operator.md");
    let check = card.parent().unwrap().join("cron-check-model-test.txt");
    private_write(
        &card,
        "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\ncron_prompts: cron-check-model-test.txt */5 * * * *\n",
    );
    private_write(&check, "Check the owned lanes.");
    let state = f
        .home
        .path()
        .join(".local/state/fleet/op-check-model-test.json");
    private_write(&state, "{}");
    std::fs::File::open(&state)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
        .unwrap();

    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    let delimiter = args.iter().position(|arg| arg == "--").unwrap();
    let prompt = args[delimiter + 1].as_str().unwrap();
    assert_eq!(
        prompt.matches("Run the stale check prompt once:").count(),
        1
    );
    assert!(prompt.contains(&format!("check file: {}\n", check.display())));
}

#[test]
fn cron_recovery_allows_each_distinct_stale_check_without_conflicting_bans() {
    let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
    let mut checks = Vec::new();
    for name in ["model-test", "second"] {
        let card = f
            .home
            .path()
            .join(format!("Code/.fleet/{name}/operator.md"));
        let check = card.parent().unwrap().join("check.txt");
        private_write(
            &card,
            &format!(
                "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name {name}\ncron_prompts: check.txt */5 * * * *\n"
            ),
        );
        private_write(&check, &format!("Check the lanes on {name}."));
        let state = f
            .home
            .path()
            .join(format!(".local/state/fleet/op-check-{name}.json"));
        private_write(&state, "{}");
        std::fs::File::open(&state)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
            .unwrap();
        checks.push(check);
    }

    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    let delimiter = args.iter().position(|arg| arg == "--").unwrap();
    let prompt = args[delimiter + 1].as_str().unwrap();
    let exclusion = "Do not run any saved job's prompt other than the stale checks listed above.";
    assert_eq!(prompt.matches(exclusion).count(), 1, "{prompt}");
    assert!(!prompt.contains("Do not run any other saved job's prompt."));
    for check in checks {
        assert!(prompt.contains(&format!(
            "Run the stale check prompt once: {}\n",
            check.display()
        )));
    }
    assert_eq!(
        prompt.matches("Run the stale check prompt once:").count(),
        2
    );
}

#[test]
fn cron_recovery_uses_the_last_completed_check_interval() {
    use chrono::Timelike;
    for (age_seconds, should_run) in [(120, true), (30, false)] {
        let mut f = Fixture::with_args("auth_crons", 600_000, false, &["--resume", "s"]);
        let started_at = std::time::SystemTime::now();
        let last_fire =
            chrono::DateTime::<chrono::Utc>::from(started_at - Duration::from_secs(60)).minute();
        let card = f.home.path().join("Code/.fleet/model-test/operator.md");
        private_write(
            &card,
            &format!(
                "operator_tab: model-test-tab\ncheck: \"$OP/op-check\" --name model-test\ncron_prompts: check.txt {},{} * * * *\n",
                (last_fire + 59) % 60,
                last_fire,
            ),
        );
        let state = f
            .home
            .path()
            .join(".local/state/fleet/op-check-model-test.json");
        private_write(&state, "{}");
        std::fs::File::open(&state)
            .unwrap()
            .set_modified(started_at - Duration::from_secs(age_seconds))
            .unwrap();

        let runs = f.recover_after_switch("s");
        let args = runs[1]["args"].as_array().unwrap();
        let delimiter = args.iter().position(|arg| arg == "--").unwrap();
        let prompt = args[delimiter + 1].as_str().unwrap();
        assert!(
            prompt.contains("check period: 60 seconds\n"),
            "expected a completed one-minute interval: {prompt}"
        );
        assert_eq!(
            prompt.contains("Run the stale check prompt once:"),
            should_run
        );
    }
}

#[test]
fn auth_recovery_keeps_launch_model_when_transcript_has_no_assistant_model() {
    let mut f = Fixture::with_args(
        "auth_recovery",
        600_000,
        false,
        &["--model=claude-opus-5-5", "--resume", "s"],
    );
    private_write(
        &f.home.path().join("s.jsonl"),
        &json!({"type":"user","message":{"role":"user","content":"synthetic first turn"}})
            .to_string(),
    );
    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    assert!(args.iter().any(|arg| arg == "--model=claude-opus-5-5"));
    let resume = args.iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(args[resume + 1], "s");
}

#[test]
fn auth_recovery_replaces_all_launch_model_forms_but_preserves_option_values() {
    let mut f = Fixture::with_args(
        "auth_recovery",
        600_000,
        false,
        &[
            "--model=claude-opus-5-5",
            "--model",
            "opus",
            "--append-system-prompt",
            "--model",
            "--resume",
            "s",
        ],
    );
    private_write(
        &f.home.path().join("s.jsonl"),
        &[
            json!({"type":"assistant","message":{"model":"claude-opus-5-5"}}),
            json!({"type":"assistant","message":{"model":"claude-fable-5-1"}}),
            json!({"type":"assistant","message":{"model":"<synthetic>"}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    );
    let runs = f.recover_after_switch("s");
    let args = runs[1]["args"].as_array().unwrap();
    assert_eq!(
        &args[2..],
        &json!([
            "--model",
            "claude-fable-5-1",
            "--append-system-prompt",
            "--model",
            "--resume",
            "s"
        ])
        .as_array()
        .unwrap()
        .clone()
    );
}

#[test]
fn auth_recovery_after_in_app_resume_keeps_the_live_conversation() {
    const WRAPPER: &str = "ebeca78f-687a-4ad7-8f05-b988a6690cb5";
    const LIVE: &str = "31555be4-b5c0-4323-ab8b-5afe6b2ca78e";
    let mut f = Fixture::with_args(
        "auth_recovery",
        600_000,
        false,
        &["--model", "opus", "--resume", WRAPPER],
    );
    let runs = f.recover_after_switch(LIVE);
    assert_ne!(runs[0]["pid"], runs[1]["pid"]);
    assert_eq!(runs[1]["token"], "token-2");
    assert_eq!(runs[1]["run"], runs[0]["run"]);
    assert_eq!(runs[1]["session"]["account_id"], ACCOUNT);
    let args = runs[1]["args"].as_array().unwrap();
    let resume = args.iter().position(|arg| arg == "--resume").unwrap();
    eprintln!(
        "LIVEID wrapper={WRAPPER} live={LIVE} relaunched={}",
        args[resume + 1]
    );
    assert_eq!(args[resume + 1], LIVE);
}

#[test]
fn auth_recovery_follows_a_session_switch_seen_during_shutdown() {
    const WRAPPER: &str = "ebeca78f-687a-4ad7-8f05-b988a6690cb5";
    const LIVE: &str = "31555be4-b5c0-4323-ab8b-5afe6b2ca78e";
    // A synthetic third conversation, reported by the real child after SIGTERM.
    const LATE: &str = "92f1f6f1-0000-4000-8000-000000000001";
    let mut f = Fixture::with_args("resume_on_term", 600_000, false, &["--resume", WRAPPER]);
    std::fs::write(f.home.path().join("late-session"), LATE).unwrap();
    let runs = f.recover_after_switch(LIVE);
    assert_eq!(
        std::fs::read_to_string(f.home.path().join("late-session-observed")).unwrap(),
        LATE
    );
    assert_ne!(runs[0]["pid"], runs[1]["pid"]);
    assert_eq!(runs[1]["run"], runs[0]["run"]);
    assert_eq!(runs[1]["session"]["account_id"], ACCOUNT);
    let args = runs[1]["args"].as_array().unwrap();
    let resume = args.iter().position(|arg| arg == "--resume").unwrap();
    eprintln!(
        "LIVEID before-signal={LIVE} during-shutdown={LATE} relaunched={}",
        args[resume + 1]
    );
    assert_eq!(args[resume + 1], LATE);
}

#[test]
fn in_app_resume_retargets_launch_identity_forms_and_unbound_sessions() {
    const WRAPPER: &str = "ebeca78f-687a-4ad7-8f05-b988a6690cb5";
    const LIVE: &str = "31555be4-b5c0-4323-ab8b-5afe6b2ca78e";
    let resume = format!("--resume={WRAPPER}");
    let session = format!("--session-id={WRAPPER}");
    let prompt = format!("--resume={LIVE}");
    for args in [
        vec![resume.as_str()],
        vec!["-r", WRAPPER],
        vec!["--session-id", WRAPPER],
        vec![session.as_str()],
        vec![],
        vec!["--resume", "--verbose"],
        vec!["--continue"],
        vec!["--resume", WRAPPER, "--", prompt.as_str()],
    ] {
        eprintln!("LIVEID launch arguments: {args:?}, expected={LIVE}");
        let mut f = Fixture::with_args("auth_recovery", 600_000, false, &args);
        let runs = f.recover_after_switch(LIVE);
        let relaunched = runs[1]["args"].as_array().unwrap();
        let resume = relaunched.iter().position(|arg| arg == "--resume").unwrap();
        assert_eq!(relaunched[resume + 1], LIVE, "{args:?}");
        assert!(!relaunched.iter().any(|arg| arg == prompt.as_str()));
    }
}

#[test]
fn in_app_resume_retargets_search_terms_and_fork_launches() {
    const WRAPPER: &str = "ebeca78f-687a-4ad7-8f05-b988a6690cb5";
    const LIVE: &str = "31555be4-b5c0-4323-ab8b-5afe6b2ca78e";
    const FORK: &str = "92f1f6f1-0000-4000-8000-000000000001";
    for args in [
        vec!["--resume", WRAPPER, "--fork-session"],
        vec!["--resume", "auth"],
        vec!["--resume", "synthetic-session"],
        vec!["--session-id", FORK, "--resume", WRAPPER, "--fork-session"],
    ] {
        eprintln!("LIVEID launch arguments: {args:?}, expected={LIVE}");
        let mut f = Fixture::with_args("auth_recovery", 600_000, false, &args);
        let runs = f.recover_after_switch(LIVE);
        let relaunched = runs[1]["args"].as_array().unwrap();
        let resume = relaunched.iter().position(|arg| arg == "--resume").unwrap();
        assert_eq!(relaunched[resume + 1], LIVE, "{args:?}");
    }
}

#[test]
fn a_failed_bound_resume_stops_without_creating_an_unbound_child() {
    const WRAPPER: &str = "ebeca78f-687a-4ad7-8f05-b988a6690cb5";
    const LIVE: &str = "31555be4-b5c0-4323-ab8b-5afe6b2ca78e";
    let mut f = Fixture::with_args("auth_resume_fails", 600_000, false, &["--resume", WRAPPER]);
    f.switch_session(LIVE);
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while f.child.as_mut().unwrap().try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(f.child.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = f.child.take().unwrap().wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    let runs = f.runs();
    assert_eq!(
        runs.len(),
        2,
        "a bound launch must never become a fresh child"
    );
    let args = runs[1]["args"].as_array().unwrap();
    let resume = args.iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(args[resume + 1], LIVE);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(LIVE) && stderr.contains("authentication recovery stopped"));
}

#[test]
fn a_revoked_idle_child_automatically_resumes_the_same_session_and_account() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    let first = f.run();
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && f.runs().len() < 2 {
        std::thread::sleep(Duration::from_millis(20));
    }
    let requests = f.state.lock().unwrap().provider_requests.clone();
    assert!(
        requests
            .iter()
            .any(|r| r["status"] == 401 && r["revoked"] == true),
        "the synthetic provider must reject the held grant before testing recovery"
    );
    assert!(requests[0]["at"].as_i64().unwrap() < first["session"]["expires_at"].as_i64().unwrap());
    let runs = f.runs();
    assert_eq!(
        runs.len(),
        2,
        "an idle child with a provider-rejected grant must restart before ten minutes of quiet"
    );
    assert_ne!(runs[1]["pid"], first["pid"]);
    assert_eq!(runs[1]["token"], "token-2");
    assert_eq!(runs[1]["run"], first["run"]);
    assert_eq!(runs[1]["session"]["account_id"], ACCOUNT);
    let args = runs[1]["args"].as_array().unwrap();
    let resume = args.iter().position(|a| a == "--resume").unwrap();
    assert_eq!(args[resume + 1], "s");
    std::fs::write(f.home.path().join("release"), "").unwrap();
    let output = f.child.take().unwrap().wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(23));
}

#[test]
fn rejected_grant_resumes_with_an_equal_or_shorter_lived_successor() {
    for expiry_delta in [0, -60_000] {
        let mut f = Fixture::with_restart_deadline(
            "auth_recovery",
            600_000,
            false,
            &["--resume", "s"],
            None,
        );
        f.wait("quiet_window", "deferred");
        let old_expiry = f.run()["session"]["expires_at"].as_i64().unwrap();
        {
            let mut server = f.state.lock().unwrap();
            server.generation += 1;
            server.expires_at = old_expiry + expiry_delta;
        }
        std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
        let runs = f.wait_recovered();
        assert_eq!(runs[1]["session"]["expires_at"], old_expiry + expiry_delta);
        assert_eq!(
            runs[1]["session"]["account_id"],
            runs[0]["session"]["account_id"]
        );
        f.finish_recovered();
    }
}

#[test]
fn blocked_auth_recovery_resumes_despite_a_recent_cron_fire() {
    let mut f =
        Fixture::with_restart_deadline("auth_recovery", 600_000, false, &["--resume", "s"], None);
    f.wait("quiet_window", "deferred");
    let first = f.run();
    let fire = json!({"type":"user","sessionId":"s","wakeupSource":"schedule_wakeup",
        "timestamp":chrono::Utc::now().to_rfc3339()});
    let transcript = f.home.path().join("s.jsonl");
    std::fs::write(&transcript, format!("{fire}\n")).unwrap();
    private_write(
        &f.directory().join("model-transcript.json"),
        &json!({"path":transcript,"session_id":"s"}).to_string(),
    );
    f.wait("cron_cooldown", "deferred");
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let runs = f.wait_recovered();
    assert_eq!(runs[1]["run"], first["run"]);
    assert_eq!(runs[1]["token"], "token-2");
    assert!(
        f.state
            .lock()
            .unwrap()
            .provider_requests
            .iter()
            .any(|req| req["status"] == 401
                && req["revoked"] == true
                && req["at"].as_i64().unwrap() < first["session"]["expires_at"].as_i64().unwrap())
    );
    f.finish_recovered();
}

#[test]
fn auth_recovery_waits_for_a_running_turn_before_its_configured_deadline() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    f.revoke();
    // Deliver the rejected turn and the next prompt in one monitor sample.
    use std::io::Write;
    let failed = json!({"at":chrono::Utc::now().timestamp_millis(),"event":"StopFailure","session_id":"s","error":"authentication_failed"});
    let prompt = json!({"at":chrono::Utc::now().timestamp_millis(),"event":"UserPromptSubmit","session_id":"s"});
    std::fs::OpenOptions::new()
        .append(true)
        .open(f.directory().join("events"))
        .unwrap()
        .write_all(format!("{failed}\n{prompt}\n").as_bytes())
        .unwrap();
    f.wait("running_turn", "blocked");
    assert_eq!(
        f.runs().len(),
        1,
        "do not interrupt the turn on auth failure"
    );
    assert!(!f.home.path().join("terminated").exists());
    f.wait_recovered();
    f.finish_recovered();
}

#[test]
fn auth_recovery_resumes_through_background_task_grace() {
    let mut f =
        Fixture::with_restart_deadline("task_grace", 600_000, false, &["--resume", "s"], None);
    f.wait("background_task", "deferred");
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    f.wait("background_task", "blocked");
    f.wait_recovered();
    let journal = f.journal();
    assert!(journal.iter().all(|row| row["event"] != "restart_forced"));
    let signals: Vec<_> = journal
        .iter()
        .filter(|row| row["event"] == "restart_background_task_grace_elapsed")
        .collect();
    assert_eq!(signals.len(), 1);
    assert_eq!(signals[0]["cause"], "auth_recovery");
    assert_eq!(signals[0]["session_id"], "s");
    assert_eq!(signals[0]["grace_secs"], 1);
    assert!(signals[0]["auth_failed_at"].is_i64());
    assert!(!f.home.path().join("task-done").exists());
    f.finish_recovered();
}

#[test]
fn revoked_token_restarts_despite_background_task() {
    let mut f = Fixture::start("task", 600_000, false);
    f.wait("background_task", "deferred");
    assert!(f.home.path().join("task-progress").exists());
    assert!(!f.home.path().join("task-done").exists());
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    f.wait_recovered();
    assert!(
        f.state
            .lock()
            .unwrap()
            .provider_requests
            .iter()
            .any(|request| { request["status"] == 401 && request["revoked"] == true })
    );
    assert!(f.home.path().join("terminated").exists());
    assert!(
        !f.home.path().join("task-done").exists(),
        "tK case: recovery must stop the revoked child and its task before natural task completion"
    );
    let forced: Vec<_> = f
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "restart_forced")
        .collect();
    assert_eq!(forced.len(), 1, "count each actual forced restart once");
    assert_eq!(
        forced[0]["metric"]["name"],
        "claudectl_restart_forced_total"
    );
    assert_eq!(forced[0]["metric"]["value"], 1);
    assert_eq!(forced[0]["route"], "voice_inbox");
    std::thread::sleep(Duration::from_millis(450));
    f.finish_recovered();
}

#[test]
fn a_renewal_drops_a_launch_prompt_after_the_option_delimiter() {
    const PROMPT: &str = "--literal first request";
    let mut f = Fixture::with_args("idle", 1_500, false, &["--model", "opus", "--", PROMPT]);
    f.wait("quiet_window", "warn");
    f.state.lock().unwrap().life_ms = 600_000;
    let runs = f.wait_recovered();
    assert_eq!(
        &runs[0]["args"].as_array().unwrap()[2..],
        ["--model", "opus", "--", PROMPT]
    );
    assert_eq!(
        &runs[1]["args"].as_array().unwrap()[2..],
        ["--model", "opus", "--resume", "s"]
    );
    f.finish_recovered();
}

#[test]
fn a_natural_renewal_preserves_the_original_herdr_environment() {
    let mut f = Fixture::start("herdr_renewal", 1_500, true);
    f.wait("quiet_window", "warn");
    f.state.lock().unwrap().life_ms = 600_000;
    let runs = f.wait_recovered();
    for (key, value) in HERDR_LAUNCH {
        assert_eq!(runs[0]["terminal_env"][key], value, "first launch {key}");
        assert_eq!(runs[1]["terminal_env"][key], value, "renewed launch {key}");
    }
    for key in ["HC_TERMINAL_ID", "HC_SCOPE", "HC_TERMINAL_SOCKET"] {
        assert!(runs[0]["terminal_env"][key].is_string());
        assert_eq!(runs[1]["terminal_env"][key], runs[0]["terminal_env"][key]);
    }
    let output = f.finish_recovered();
    assert!(!String::from_utf8_lossy(&output.stdout).contains("\u{1b}]7501;"));
}

#[test]
fn native_claude_reports_status_after_token_renewal_without_herdr_environment() {
    let mut f = Fixture::start("hc_renewal", 1_500, true);
    f.wait("quiet_window", "warn");
    f.state.lock().unwrap().life_ms = 600_000;
    let runs = f.wait_recovered();
    for run in &runs {
        for (key, _) in HERDR_LAUNCH {
            assert!(run["terminal_env"][key].is_null());
        }
        assert_eq!(run["terminal_env"]["HC_TERMINAL_ID"], "t39q");
    }
    let output = f.finish_recovered();
    let terminal = String::from_utf8_lossy(&output.stdout);
    let (original, renewed) = terminal
        .split_once("claudectl: server token renewed; resuming session")
        .expect("a real token renewal must separate the two launches");
    for (launch, transcript) in [("renewed", renewed), ("original", original)] {
        assert!(!transcript.contains("\u{1b}]7501;state=blocked:"));
        for state in ["idle", "working", "done"] {
            let frame = format!("\u{1b}]7501;state={state}:app=claude-code\u{1b}\\");
            assert_eq!(
                transcript.matches(&frame).count(),
                1,
                "{launch} Claude must report {state} once from the terminal foreground"
            );
        }
    }
}

#[test]
fn expiry_restarts_even_after_hook_failure() {
    let mut f = Fixture::start("hook_error", 1_500, false);
    f.wait("evidence_unknown", "warn");
    f.state.lock().unwrap().life_ms = 600_000;
    f.wait_recovered();
    f.finish_recovered();
}

#[test]
fn a_corrupt_log_cannot_hide_a_later_revoked_token_failure() {
    use std::io::Write;
    for damaged in [b"broken record\n".as_slice(), b"partial record".as_slice()] {
        let mut f = Fixture::start("auth_recovery", 600_000, false);
        f.wait("quiet_window", "deferred");
        std::fs::OpenOptions::new()
            .append(true)
            .open(f.directory().join("events"))
            .unwrap()
            .write_all(damaged)
            .unwrap();
        f.revoke();
        std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
        f.wait_recovered();
        f.finish_recovered();
    }
}

#[test]
fn an_external_child_sigterm_ends_a_blocked_run_with_143() {
    let mut f = Fixture::start("hold", 600_000, false);
    f.wait("explicit_hold", "deferred");
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let status = f.wait("explicit_hold", "blocked");
    assert_eq!(status["cause"], "auth_recovery");
    let pid = f.run()["pid"].as_i64().unwrap() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let output = f.child.take().unwrap().wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(143));
    assert_eq!(f.runs().len(), 1);
}

#[test]
fn a_child_ignoring_sigterm_is_killed_after_the_save_grace_and_resumed() {
    let mut f = Fixture::start("ignore_term", 1_500, false);
    f.wait("quiet_window", "warn");
    f.state.lock().unwrap().life_ms = 600_000;
    let start = Instant::now();
    let end = start + Duration::from_secs(25);
    while f.runs().len() < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(f.home.path().join("term-received").exists());
    assert!(
        start.elapsed() >= Duration::from_secs(20),
        "allow Claude to save before SIGKILL"
    );
    assert_eq!(
        f.runs().len(),
        2,
        "a leader ignoring SIGTERM must not strand recovery"
    );
    f.finish_recovered();
}

#[test]
fn an_explicit_exit_during_forced_shutdown_is_not_resumed() {
    let mut f = Fixture::start("exit_race", 1_500, false);
    f.wait("quiet_window", "warn");
    f.state.lock().unwrap().life_ms = 600_000;
    std::fs::write(
        f.home.path().join("exit-at"),
        chrono::Utc::now().timestamp_millis().to_string(),
    )
    .unwrap();
    let end = Instant::now() + Duration::from_secs(4);
    while f.child.as_mut().unwrap().try_wait().unwrap().is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        f.child.as_mut().unwrap().try_wait().unwrap().is_some(),
        "do not reopen an explicitly ended conversation"
    );
    let output = f.child.take().unwrap().wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(23));
    assert_eq!(f.runs().len(), 1);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("resuming session"));
}

#[test]
fn failed_recovery_attempt_is_counted_once_then_recovers() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    {
        let mut state = f.state.lock().unwrap();
        state.current_revoked = true;
        state.token_failures = 1;
    }
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    f.wait_recovered();
    let failures: Vec<_> = f
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "recovery_failed")
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["reason"], "acquire");
    assert_eq!(
        failures[0]["metric"]["name"],
        "claudectl_recovery_failed_total"
    );
    assert_eq!(failures[0]["metric"]["value"], 1);
    assert_eq!(failures[0]["route"], "voice_inbox");
    f.finish_recovered();
}

#[test]
fn unavailable_throttle_storage_does_not_drop_a_recovery_failure() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    let streak = f.directory().join("recovery-failures.json");
    if streak.exists() {
        std::fs::remove_file(&streak).unwrap();
    }
    std::fs::create_dir(&streak).unwrap();
    {
        let mut state = f.state.lock().unwrap();
        state.current_revoked = true;
        state.token_failures = 21;
    }
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    f.wait_recovered();
    let failures: Vec<_> = f
        .journal()
        .into_iter()
        .filter(|event| event["metric"]["name"] == "claudectl_recovery_failed_total")
        .collect();
    assert_eq!(failures.len(), 21);
    assert!(
        failures.iter().all(
            |event| event["reason"] == "acquire" && event["throttle_state_unavailable"] == true
        )
    );
    assert_eq!(
        failures
            .iter()
            .filter(|event| event["route"] == "voice_inbox")
            .count(),
        11
    );
    f.finish_recovered();
}

#[test]
fn auth_failure_messages_trigger_recovery_without_logging_raw_details() {
    for mode in ["auth_revoked", "auth_expired", "auth_login"] {
        let mut f = Fixture::start(mode, 600_000, false);
        f.wait("quiet_window", "deferred");
        f.state.lock().unwrap().pause_observe = true;
        f.revoke();
        std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        let events = loop {
            let events = std::fs::read_to_string(f.directory().join("events")).unwrap_or_default();
            if events.contains("authentication_failed") || Instant::now() >= end {
                assert!(events.contains("authentication_failed"));
                break events;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!events.contains("error_details"));
        f.state.lock().unwrap().pause_observe = false;
        f.wait_recovered();
        assert!(
            !f.journal()
                .iter()
                .any(|event| event.to_string().contains("token-"))
        );
        f.finish_recovered();
    }
}

#[test]
fn a_held_restart_lock_cannot_block_expired_token_recovery() {
    let mut f = Fixture::start("busy", 1_500, false);
    f.wait("running_turn", "warn");
    f.state.lock().unwrap().life_ms = 600_000;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.directory().join("restart.lock"))
        .unwrap();
    lock.lock().unwrap();
    f.wait_recovered();
    drop(lock);
    f.finish_recovered();
}

#[test]
fn ordinary_restart_lock_contention_does_not_poison_admission() {
    let mut f = Fixture::start("idle", 3_600_000, false);
    f.wait("quiet_window", "deferred");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.directory().join("restart.lock"))
        .unwrap();
    lock.lock().unwrap();
    std::thread::sleep(Duration::from_millis(350));
    drop(lock);
    f.wait("quiet_window", "deferred");
    std::fs::write(f.home.path().join("submit"), "").unwrap();
    f.wait("running_turn", "deferred");
    f.finish();
}

#[test]
fn a_busy_journal_does_not_drop_a_forced_restart_metric() {
    let mut f = Fixture::with_restart_deadline(
        "auth_recovery",
        600_000,
        false,
        &["--resume", "s"],
        Some("0"),
    );
    f.wait("quiet_window", "deferred");
    let journal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            f.home
                .path()
                .join(".claudectl/server/restart-decisions.jsonl"),
        )
        .unwrap();
    journal.lock().unwrap();
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    f.wait_recovered();
    assert_eq!(
        f.journal()
            .iter()
            .filter(|event| event["event"] == "restart_forced")
            .count(),
        1
    );
    drop(journal);
    f.finish_recovered();
}

#[test]
fn a_failed_recovery_spawn_is_counted_once() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    std::fs::set_permissions(
        f.directory().join("claude"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(4);
    while f.child.as_mut().unwrap().try_wait().unwrap().is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.child.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = f.child.take().unwrap().wait_with_output().unwrap();
    assert!(!output.status.success());
    let failures: Vec<_> = f
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "recovery_failed")
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["reason"], "spawn");
    assert_eq!(failures[0]["held_revision"], "revision-1");
    assert_eq!(failures[0]["current_revision"], "revision-2");
}

#[test]
fn repeated_failures_keep_all_metrics_and_throttle_voice_notices() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    {
        let mut state = f.state.lock().unwrap();
        state.current_revoked = true;
        state.token_failures = 21;
    }
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    f.wait_recovered();
    let events = f.journal();
    let failures: Vec<_> = events
        .iter()
        .filter(|event| event["metric"]["name"] == "claudectl_recovery_failed_total")
        .collect();
    assert_eq!(
        failures.len(),
        21,
        "retain a counter increment for every failed attempt"
    );
    assert_eq!(
        failures
            .iter()
            .filter(|event| event["route"] == "voice_inbox")
            .count(),
        11
    );
    assert_eq!(
        failures
            .iter()
            .filter(|event| event["event"] == "recovery_failed")
            .count(),
        11
    );
    f.finish_recovered();
}

#[test]
fn an_auth_recovery_preserves_terminal_foreground_for_the_same_session() {
    let mut f = Fixture::start("auth_recovery", 600_000, true);
    f.wait("quiet_window", "deferred");
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let runs = f.wait_recovered();
    assert!(
        runs.iter()
            .all(|run| run["tty"] == true && run["foreground"] == true)
    );
    f.finish_recovered();
}

#[test]
fn recent_terminal_input_does_not_defer_blocked_auth_recovery() {
    use std::io::Write;
    let mut f =
        Fixture::with_restart_deadline("auth_typing", 600_000, true, &["--model", "opus"], None);
    f.wait("quiet_window", "deferred");
    f.child
        .as_mut()
        .unwrap()
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"x")
        .unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    while !f.home.path().join("typed-progress").exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        f.home.path().join("typed-progress").exists(),
        "owned PTY must deliver input"
    );
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let runs = f.wait_recovered();
    assert!(
        runs.iter()
            .all(|run| run["tty"] == true && run["foreground"] == true)
    );
    f.finish_recovered();
}

#[test]
fn a_naturally_expired_busy_child_uses_the_renewal_deadline() {
    let mut f = Fixture::start("busy", 1_500, false);
    f.wait("running_turn", "warn");
    assert!(f.home.path().join("busy-progress").exists());
    f.state.lock().unwrap().life_ms = 600_000;
    f.wait_recovered();
    assert!(!f.home.path().join("become-idle").exists());
    let forced: Vec<_> = f
        .journal()
        .into_iter()
        .filter(|e| e["event"] == "restart_forced")
        .collect();
    assert_eq!(forced.len(), 1);
    assert_eq!(forced[0]["cause"], "renewal");
    assert!(forced[0]["auth_failed_at"].is_null());
    f.finish_recovered();
}

#[test]
fn an_auth_resume_replays_neither_the_original_task_nor_missed_jobs() {
    for mode in ["auth_recovery", "auth_prompt"] {
        let mut f = Fixture::start(mode, 600_000, false);
        f.wait("quiet_window", "deferred");
        f.revoke();
        std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
        let runs = f.wait_recovered();
        let args = runs[1]["args"].as_array().unwrap();
        assert!(
            !args.iter().any(|arg| arg
                .as_str()
                .is_some_and(|text| text.contains("Run CronList")
                    || text.contains("synthetic original task"))),
            "auth recovery must not inject a catch-up task or replay the original prompt"
        );
        f.finish_recovered();
    }
}

#[test]
fn a_failed_auth_resume_does_not_start_a_different_conversation() {
    let mut f = Fixture::start("auth_resume_fails", 600_000, false);
    f.wait("quiet_window", "deferred");
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(4);
    while f.child.as_mut().unwrap().try_wait().unwrap().is_none() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.child.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = f.child.take().unwrap().wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(
        f.runs().len(),
        2,
        "auth recovery must stop when the original conversation cannot resume, not start a fresh one"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("authentication recovery stopped"));
    let failures: Vec<_> = f
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "recovery_failed")
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["reason"], "resume");
    assert_eq!(failures[0]["held_revision"], "revision-1");
    assert_eq!(failures[0]["current_revision"], "revision-2");
}

#[test]
fn a_rejected_current_grant_is_replaced_once_at_idle_on_the_same_account() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    f.state.lock().unwrap().current_revoked = true;
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    while f.state.lock().unwrap().provider_requests.is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(f.state.lock().unwrap().provider_requests[0]["status"], 401);
    f.wait_recovered();
    std::thread::sleep(Duration::from_millis(450));
    let requests = f.state.lock().unwrap().requests.clone();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["previous_revision"] == "revision-1")
            .count(),
        1,
        "refresh only the exact rejected revision, once, after idle admission"
    );
    f.finish_recovered();
}

#[test]
fn a_successful_retry_clears_stale_auth_failure_without_rotating_the_shared_grant() {
    let mut f = Fixture::start("task", 600_000, false);
    f.wait("background_task", "deferred");
    let first = f.run();
    {
        let mut state = f.state.lock().unwrap();
        state.reject_once = true;
        state.pause_observe = true;
    }
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    while f.state.lock().unwrap().provider_requests.is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(f.state.lock().unwrap().provider_requests[0]["status"], 401);
    std::fs::write(f.home.path().join("provider-retry"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        let events = std::fs::read_to_string(f.directory().join("events")).unwrap_or_default();
        let stops = events
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["event"] == "Stop")
            .count();
        if stops >= 2 || Instant::now() >= end {
            assert!(stops >= 2);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f.state.lock().unwrap().pause_observe = false;
    assert_eq!(f.state.lock().unwrap().provider_requests[1]["status"], 200);
    f.wait("background_task", "deferred");
    assert_eq!(f.runs(), vec![first]);
    assert!(!f.home.path().join("terminated").exists());
    assert_eq!(f.state.lock().unwrap().generation, 1);
    assert!(
        f.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| r["previous_revision"].is_null())
    );
    f.finish();
}

impl Drop for Fixture {
    fn drop(&mut self) {
        {
            let mut state = self.state.lock().unwrap();
            state.pause_observe = false;
            state.pause_usage = false;
        }
        if let Some(child) = self.child.take() {
            let _ = std::fs::write(self.home.path().join("release"), "");
            let _ = child.wait_with_output();
        }
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

struct HookInput(Option<Child>);
impl HookInput {
    fn reading(f: &Fixture) -> Self {
        Self::reading_event(f, "UserPromptSubmit")
    }
    fn reading_event(f: &Fixture, event: &str) -> Self {
        use std::io::Write;
        let command = f.run()["settings"]["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut child = Command::new("/bin/sh")
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", f.home.path())
            .args(["-c", &format!("exec {command}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{{\"hook_event_name\":\"{event}\",").as_bytes())
            .unwrap();
        let hook = Self(Some(child));
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            let pid = hook.0.as_ref().unwrap().id();
            if std::fs::read_to_string(format!("/proc/{pid}/wchan"))
                .is_ok_and(|state| state.contains("pipe_read"))
            {
                return hook;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("fixture setup UNKNOWN: public hook did not reach its blocked input read");
    }
    fn submit(mut self) {
        use std::io::Write;
        let mut child = self.0.take().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"\"session_id\":\"s\"}\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn a_session_end_hook_blocked_on_input_prevents_forced_recovery() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    f.state.lock().unwrap().pause_observe = true;
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    while !f.state.lock().unwrap().observe_pending && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.state.lock().unwrap().observe_pending);
    let hook = HookInput::reading_event(&f, "SessionEnd");
    f.state.lock().unwrap().pause_observe = false;
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        f.runs().len(),
        1,
        "explicit exit intent must prevent resume"
    );
    assert!(!f.home.path().join("terminated").exists());
    f.finish();
    drop(hook);
}

#[test]
fn unreadable_session_end_intent_prevents_forced_recovery() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    std::fs::create_dir(
        f.directory()
            .join(format!("session-end-intent.{}", std::process::id())),
    )
    .unwrap();
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        f.runs().len(),
        1,
        "unreadable exit intent must not authorize resume"
    );
    assert!(!f.home.path().join("terminated").exists());
    let failures = f
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "recovery_failed")
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["stage"], "session_end_intent");
    assert_eq!(
        failures[0]["metric"]["name"],
        "claudectl_recovery_failed_total"
    );
    f.finish();
}

#[test]
fn failed_session_end_publication_is_not_an_unrelated_hook_failure() {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    let command = f.run()["settings"]["hooks"]["SessionEnd"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_owned();
    let script = format!("mkdir \"$TEST_SESSION_DIR/session-end-intent.$$\"\nexec {command}");
    let child = Command::new("/bin/sh")
        .args(["-c", &script])
        .env_clear()
        .env("HOME", f.home.path())
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("TEST_SESSION_DIR", f.directory())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let blocked = f
        .directory()
        .join(format!("session-end-intent.{}", child.id()));
    assert!(child.wait_with_output().unwrap().status.success());
    std::fs::remove_dir(blocked).unwrap();
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(f.runs().len(), 1);
    assert!(!f.home.path().join("terminated").exists());
    let failures = f
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "recovery_failed")
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["stage"], "session_end_intent");
    f.finish();
}
impl Drop for HookInput {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            drop(child.stdin.take());
            let _ = child.wait_with_output();
        }
    }
}

#[test]
fn a_prompt_hook_reading_input_cannot_block_the_auth_recovery_signal() {
    hook_input_blocks_recovery(false);
}

#[test]
fn a_prompt_hook_cannot_block_refreshing_the_rejected_current_grant() {
    hook_input_blocks_recovery(true);
}

fn hook_input_blocks_recovery(reject_current: bool) {
    let mut f = Fixture::start("auth_recovery", 600_000, false);
    f.wait("quiet_window", "deferred");
    if reject_current {
        f.state.lock().unwrap().current_revoked = true;
    } else {
        f.revoke();
    }
    f.state.lock().unwrap().pause_observe = true;
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    while !f.state.lock().unwrap().observe_pending && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        f.state.lock().unwrap().observe_pending,
        "fixture setup UNKNOWN: no pending token read"
    );
    let hook = HookInput::reading(&f);
    f.state.lock().unwrap().pause_observe = false;
    f.wait_recovered();
    assert!(f.home.path().join("terminated").exists());
    assert_eq!(
        f.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r["previous_revision"] == "revision-1")
            .count(),
        usize::from(reject_current),
    );
    hook.submit();
    f.finish_recovered();
}

#[test]
fn quiet_window_preserves_child_token_settings_and_accounting() {
    let mut f = Fixture::start("idle", 600_000, false);
    let status = f.wait("quiet_window", "deferred");
    let recorded = status["restart_deferred_total"].clone();
    let journal_len = f.journal().len();
    f.state.lock().unwrap().generation = 2; // Another client changes the available revision.
    std::thread::sleep(Duration::from_millis(350));
    assert!(f.child.as_mut().unwrap().try_wait().unwrap().is_none());
    let session: Value =
        serde_json::from_slice(&std::fs::read(f.directory().join("session.json")).unwrap())
            .unwrap();
    assert_eq!(session["renewal"], "on");
    assert_eq!(
        f.wait("quiet_window", "deferred")["restart_deferred_total"],
        recorded
    );
    assert_eq!(f.journal().len(), journal_len);
    let run = f.run();
    assert_eq!(run["settings"]["crossSessionInbound"], "accept");
    assert_eq!(run["settings"]["isolatePeerMachines"], true);
    assert_eq!(
        run["settings"]["hooks"]["Stop"].as_array().unwrap().len(),
        1
    );
    f.finish();
}

fn wait_for_journal(f: &Fixture, what: &str, found: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let end = Instant::now() + Duration::from_secs(7);
    while Instant::now() < end {
        let rows = std::fs::read_to_string(
            f.home
                .path()
                .join(".claudectl/server/restart-decisions.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect::<Vec<Value>>();
        if found(&rows) {
            return rows;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("journal never showed {what}");
}

fn rows_with<'a>(rows: &'a [Value], event: &str, reason: &str) -> Vec<&'a Value> {
    rows.iter()
        .filter(|row| row["event"] == event && row["reason"] == reason)
        .collect()
}

fn recovered_markers(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|row| row["event"] == "restart_journal_recovered")
        .collect()
}

/// FLT-2609 release drill: the status write fails after its journal row landed.
#[test]
fn restart_gate_recovers_after_a_transient_status_write_failure() {
    let mut f = Fixture::start("idle", 600_000, false);
    let total = f.wait("quiet_window", "deferred")["restart_deferred_total"].clone();
    let status = f.directory().join("restart-status.json");
    std::fs::remove_file(&status).unwrap();
    std::fs::create_dir(&status).unwrap();
    std::fs::write(f.home.path().join("submit"), "").unwrap();
    wait_for_journal(&f, "the running_turn transition", |rows| {
        rows_with(rows, "restart_skipped", "running_turn").len() == 1
    });
    let rows = f.journal().len();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        f.journal().len(),
        rows,
        "a broken status file spammed the journal"
    );
    assert!(
        status.is_dir(),
        "the wrapper must not replace the broken status path"
    );

    std::fs::remove_dir(&status).unwrap();
    let live = f.wait("running_turn", "deferred");
    assert_eq!(live["attention_required"], false);
    assert_eq!(live["restart_deferred_total"], total);
    let rows = f.journal();
    assert_eq!(rows_with(&rows, "restart_skipped", "running_turn").len(), 1);
    let markers = recovered_markers(&rows);
    assert_eq!(markers.len(), 1);
    assert!(markers[0]["uncertain_event"].is_null());

    // Journal recording resumes on the same child.
    std::fs::write(f.home.path().join("turn-done"), "").unwrap();
    f.wait("quiet_window", "deferred");
    let rows = wait_for_journal(&f, "a post-recovery row", |rows| {
        rows.iter()
            .rev()
            .take_while(|row| row["event"] != "restart_journal_recovered")
            .any(|row| row["reason"] == "quiet_window")
    });
    assert_eq!(recovered_markers(&rows).len(), 1);
    f.finish();
}

/// FLT-2609 release drill: the journal append fails; status alone is not recovery.
#[test]
fn restart_gate_recovers_after_a_transient_journal_write_failure() {
    let mut f = Fixture::start("idle", 600_000, false);
    let total = f.wait("quiet_window", "deferred")["restart_deferred_total"].clone();
    let journal = f
        .home
        .path()
        .join(".claudectl/server/restart-decisions.jsonl");
    let saved = journal.with_extension("jsonl.drill");
    std::fs::rename(&journal, &saved).unwrap();
    // The journal refuses symlinks. Renaming the saved file over this obstruction
    // restores it in one step, so the monitor cannot recreate the journal first.
    std::os::unix::fs::symlink(journal.with_extension("jsonl.absent"), &journal).unwrap();
    std::fs::write(f.home.path().join("submit"), "").unwrap();
    let blocked = f.wait("evidence_unknown", "blocked");
    assert_eq!(blocked["attention_required"], true);
    assert_eq!(blocked["restart_deferred_total"], total);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        f.wait("evidence_unknown", "blocked")["restart_deferred_total"],
        total
    );

    std::fs::rename(&saved, &journal).unwrap();
    let live = f.wait("running_turn", "deferred");
    assert_eq!(live["attention_required"], false);
    assert_eq!(live["restart_deferred_total"], total);
    let rows = f.journal();
    let markers = recovered_markers(&rows);
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0]["uncertain_event"], "restart_skipped");
    assert!(
        rows_with(&rows, "restart_skipped", "running_turn").is_empty(),
        "the uncertain append must not be retried"
    );

    std::fs::write(f.home.path().join("turn-done"), "").unwrap();
    f.wait("quiet_window", "deferred");
    wait_for_journal(&f, "a post-recovery row", |rows| {
        rows.iter()
            .rev()
            .take_while(|row| row["event"] != "restart_journal_recovered")
            .any(|row| row["reason"] == "quiet_window")
    });
    assert_eq!(recovered_markers(&f.journal()).len(), 1);
    f.finish();
}

#[test]
fn a_pending_replacement_does_not_wait_on_further_server_reads() {
    let mut f = Fixture::start("busy", 3_600_000, false);
    f.wait("running_turn", "deferred");
    let before = f.state.lock().unwrap().requests.len();
    f.revoke();
    let end = Instant::now() + Duration::from_secs(3);
    while f.state.lock().unwrap().requests.len() <= before && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.state.lock().unwrap().requests.len() > before);
    // Let the observing response reach the wrapper, then verify admission keeps
    // progressing from its snapshot instead of depending on another HTTP request.
    std::thread::sleep(Duration::from_millis(150));
    let observed = f.state.lock().unwrap().requests.len();
    std::thread::sleep(Duration::from_millis(350));
    let after = f.state.lock().unwrap().requests.len();
    assert_eq!(after, observed);
    f.finish();
}

#[test]
fn expired_sessions_recover_despite_each_workload_blocker() {
    for mode in ["busy", "task", "hold", "hook_error", "damaged"] {
        let mut f = Fixture::start(mode, 1_500, false);
        let end = Instant::now() + Duration::from_secs(3);
        while !f.home.path().join("ready").exists() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(f.home.path().join("ready").exists());
        let hold = f.home.path().join(".claudectl/server/holds").join(format!(
            "{}.json",
            f.directory().file_name().unwrap().to_str().unwrap()
        ));
        let held = std::fs::read(&hold).ok();
        f.state.lock().unwrap().life_ms = 600_000;
        if mode == "hold" {
            f.wait("explicit_hold", "blocked");
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(f.runs().len(), 1);
            assert!(!f.home.path().join("terminated").exists());
            assert_eq!(
                std::fs::read(&hold).unwrap(),
                held.as_ref().unwrap().as_slice()
            );
            let blocked = f
                .journal()
                .into_iter()
                .filter(|event| event["event"] == "restart_blocked_by_hold")
                .collect::<Vec<_>>();
            assert_eq!(blocked.len(), 1);
            assert_eq!(blocked[0]["hold"]["reason"], "FLT-553 synthetic step");
            std::fs::write(f.home.path().join("end-hold"), "").unwrap();
        }
        f.wait_recovered();
        if held.is_some() {
            assert!(!hold.exists());
            let forced = f
                .journal()
                .into_iter()
                .filter(|event| event["event"] == "restart_forced")
                .collect::<Vec<_>>();
            assert_eq!(forced.len(), 1);
            assert!(forced[0]["hold"].is_null());
        }
        f.finish_recovered();
    }
}

#[test]
fn an_expired_child_without_a_session_id_never_claims_auth_recovery() {
    let mut f = Fixture::start("no_hooks", 1_500, false);
    f.wait("evidence_unknown", "warn");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(f.runs().len(), 1);
    assert!(
        f.journal()
            .iter()
            .all(|event| event["cause"] != "auth_recovery")
    );
    f.finish();
}

#[test]
fn later_prompts_and_non_task_helpers_do_not_bypass_the_quiet_window() {
    for mode in ["idle", "extra"] {
        let mut f = Fixture::start(mode, 600_000, false);
        f.wait("quiet_window", "deferred");
        std::fs::write(f.home.path().join("submit"), "").unwrap();
        f.wait("running_turn", "deferred");
        std::fs::write(f.home.path().join("turn-done"), "").unwrap();
        f.wait("quiet_window", "deferred");
        f.finish();
    }
}

#[test]
fn an_idle_terminal_session_keeps_foreground_until_its_owner_exits() {
    let mut f = Fixture::start("idle", 600_000, true);
    f.wait("quiet_window", "deferred");
    assert_eq!(f.run()["tty"], true);
    assert_eq!(f.run()["foreground"], true);
    f.finish();
}

#[test]
fn a_one_shot_run_still_refreshes_the_usage_cache() {
    let mut f = Fixture::start("one_shot", 600_000, false);
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        let reads = f.state.lock().unwrap().usage_requests;
        if reads > 0 || Instant::now() >= end {
            assert!(reads > 0);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    f.finish();
}

#[test]
fn a_paused_usage_read_does_not_delay_revoked_token_recovery() {
    let mut f = Fixture::start("paused_usage", 600_000, false);
    f.wait("quiet_window", "deferred");
    let end = Instant::now() + Duration::from_secs(3);
    while f.state.lock().unwrap().usage_requests == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(f.state.lock().unwrap().usage_requests > 0);
    f.revoke();
    std::fs::write(f.home.path().join("provider-probe"), "").unwrap();
    f.wait_recovered();
    assert!(f.state.lock().unwrap().pause_usage);
    f.state.lock().unwrap().pause_usage = false;
    f.finish_recovered();
}
