//! The computer being controlled: it receives the other computer's mouse and keyboard.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::clipboard::{self, Copied};
use crate::config::{self, key, Config};
use crate::discovery::{self, Seeker};
use crate::files::{self, Log};
use crate::link::{Link, Urgency};
use crate::control::Remote;
use crate::proto::{self, Event, Framer};
use crate::unlock::{self, Answer, Pin};
use crate::{page, pairing, screen, status, tls};

const RECONNECT: Duration = Duration::from_secs(3);
const SILENCE: Duration = Duration::from_secs(15);
const PUBLISH_EVERY: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const KNOWN_HOSTS: usize = 6;
const LINKED_CHECK: Duration = Duration::from_secs(1);

struct Shared {
    cfg: RwLock<Config>,
    log: Log,
    link: Mutex<Option<Arc<Link>>>,
    remote: Option<Remote>,
    receiver: Mutex<files::Receiver>,
    clipboard: clipboard::Watcher,
    identity_changed: AtomicBool,
    trouble: Mutex<String>,
    crossing: Mutex<Crossing>,
}

impl Shared {
    fn cfg(&self) -> std::sync::RwLockReadGuard<'_, Config> {
        self.cfg.read().unwrap_or_else(|e| e.into_inner())
    }

    fn link(&self) -> Option<Arc<Link>> {
        self.link.lock().ok().and_then(|l| l.clone()).filter(|l| l.alive())
    }
}

static UNLOCKING: AtomicBool = AtomicBool::new(false);

pub fn run(running: Arc<AtomicBool>, log: Log) -> Result<(), crate::Stop> {
    page::take_and_tell(&*log);
    let cfg = config::load();
    let reach = screen::size(&cfg).reach();
    let remote = match Remote::start() {
        Ok(r) => Some(r),
        Err(e) => {
            log(e.clone());
            page::tell("Flow cannot control this computer", &e);
            None
        }
    };
    files::clear_temporary();

    let (copied_tx, copied_rx) = mpsc::channel();
    let clipboard = clipboard::Watcher::new(copied_tx, &log);
    clipboard.follow(&cfg);
    let sweep = cfg.str(key::SERVER_HOST).is_empty() && cfg.str(key::ADDRESS).is_empty();
    let seeker = cfg.bool(key::DISCOVERY).then(|| {
        let log = log.clone();
        Seeker::start(sweep, move |m| log(m))
    });
    log(format!(
        "Flow {}; screen {}x{}; looking for the other machine",
        env!("CARGO_PKG_VERSION"),
        reach.0,
        reach.1
    ));

    let me = Arc::new(Shared {
        cfg: RwLock::new(cfg),
        log: log.clone(),
        link: Mutex::new(None),
        remote,
        receiver: Mutex::new(files::Receiver::new(log.clone())),
        clipboard,
        identity_changed: AtomicBool::new(false),
        trouble: Mutex::new(String::new()),
        crossing: Mutex::new(Crossing::default()),
    });
    let seeker = Arc::new(seeker);
    pass_on(&me, copied_rx);
    let _publishing = keep_published(&me, &seeker, &running);
    stay_linked(&me, &seeker, &running)?;
    if let Some(link) = me.link() {
        link.close();
    }
    drop(_publishing);
    status::clear();
    Ok(())
}

fn pass_on(me: &Arc<Shared>, copied: mpsc::Receiver<Copied>) {
    let sender = Arc::new(files::Sender::new(deliver(me), me.log.clone()));
    clipboard::announce_each(
        copied,
        Arc::downgrade(me),
        sender,
        |me| me.link().and_then(|_| clipboard::facts(&me.cfg(), &me.log)),
        |me, m, urgency| {
            if let Some(link) = me.link() {
                link.send(m, urgency);
            }
        },
    );
}

fn keep_published(me: &Arc<Shared>, seeker: &Arc<Option<Seeker>>, running: &Arc<AtomicBool>) -> crate::Stopping {
    let (me, seeker, running) = (me.clone(), seeker.clone(), running.clone());
    crate::Stopping::spawn(move |bell| {
        let mut seen = config::mtime();
        while running.load(Ordering::Relaxed) && !bell.rung() {
            page::take_and_tell(&*me.log);
            if config::mtime() != seen {
                seen = config::mtime();
                let fresh = config::load();
                let moved = fresh.str(key::SERVER_ID) != me.cfg().str(key::SERVER_ID);
                me.clipboard.follow(&fresh);
                if let Ok(mut c) = me.cfg.write() {
                    *c = fresh;
                }
                if moved {
                    if let Some(link) = me.link() {
                        link.close();
                    }
                }
            }
            publish(&me, seeker.as_ref().as_ref());
            bell.sleep(PUBLISH_EVERY);
        }
    })
}

fn stay_linked(me: &Arc<Shared>, seeker: &Arc<Option<Seeker>>, running: &AtomicBool) -> Result<(), crate::Stop> {
    let mut last_said = String::new();
    let (mut watch, mut failures, mut moved) = (Watch::new(), 0u32, false);
    while running.load(Ordering::Relaxed) {
        if me.cfg().controls() {
            break;
        }
        if moved {
            failures = 0;
            if let Some(link) = me.link() {
                (me.log)("this computer slept or changed network, so the link is made again".into());
                link.close();
            }
        }
        if me.remote.as_ref().is_some_and(Remote::lost) {
            if let Some(link) = me.link() {
                link.close();
            }
            return Err(crate::Stop::Gone);
        }
        if let Some(link) = me.link().filter(|l| l.quiet_for() > SILENCE) {
            (me.log)("the other computer has stopped responding".into());
            link.close();
        }
        if me.link().is_none() {
            match session(me, seeker.as_ref().as_ref()) {
                Err(e) if e != last_said => {
                    failures += 1;
                    (me.log)(format!("Not connected: {e}{} Trying again.", if e.ends_with('.') { "" } else { "." }));
                    last_said = e;
                }
                Err(_) => failures += 1,
                Ok(()) => {
                    failures = 0;
                    last_said.clear();
                }
            }
            publish(me, seeker.as_ref().as_ref());
        }
        moved = pause(if me.link().is_some() { LINKED_CHECK } else { retry_wait(failures) }, running, &mut watch);
    }
    Ok(())
}

fn deliver(me: &Arc<Shared>) -> files::Deliver {
    let me = Arc::downgrade(me);
    Arc::new(move |kind, body| me.upgrade().and_then(|me| me.link()).is_some_and(|l| l.send(proto::pack(kind, &body), Urgency::Wait)))
}

fn publish(me: &Shared, seeker: Option<&Seeker>) {
    let cfg = me.cfg();
    let asking = (!cfg.str(key::ASKING).is_empty()).then(|| {
        json!({"name": cfg.str(key::SERVER_NAME), "number": cfg.str(key::PAIR_CODE)})
    });
    let mut found = seeker.map(|s| s.found(Some("server"))).unwrap_or_default();
    let mut ids = std::collections::HashSet::new();
    found.retain(|f| ids.insert(f["id"].to_string()));
    let found: Vec<Value> = found
        .iter()
        .map(|f| {
json!({"id": f["id"], "name": f.get("name").unwrap_or(&f["host"]), "host": f["host"]})
        })
        .collect();
    status::write(&json!({
        (status::key::ROLE): "controlled",
        (status::key::RUNNING): true,
        (status::key::CONNECTED): me.link().is_some(),
        (status::key::SERVER): cfg.str(key::SERVER_HOST),
        (status::key::SERVER_NAME): cfg.str(key::SERVER_NAME),
        (status::key::IDENTITY_CHANGED): me.identity_changed.load(Ordering::Relaxed),
        (status::key::TROUBLE): me.trouble.lock().map(|t| t.clone()).unwrap_or_default(),
        (status::key::CLIPBOARD): me.clipboard.get().and_then(|c| c.route.lock().ok().map(|r| r.clone())),
        (status::key::CONTROL): me.remote.is_some(),
        (status::key::FOUND): found,
        (status::key::ASKING): asking,
    }));
}

fn find_hosts(cfg: &Config, servers: &[Value]) -> Vec<(String, u16)> {
    let Ok(own) = u16::try_from(cfg.i64(key::PORT)) else { return Vec::new() };
    let port = |v: &Value| v["port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(own);
    let wanted = cfg.str(key::SERVER_ID);
    let mut hosts: Vec<(String, u16)> = servers
        .iter()
        .filter(|e| if wanted.is_empty() { true } else { e["id"] == wanted.as_str() })
        .take(if wanted.is_empty() { 1 } else { usize::MAX })
        .filter_map(|e| Some((e["host"].as_str()?.to_string(), port(e))))
        .collect();
    let typed = [cfg.str(key::ADDRESS), cfg.str(key::SERVER_HOST)];
    for host in typed.into_iter().chain(known_hosts(cfg)) {
        if !host.is_empty() && !hosts.iter().any(|(h, _)| *h == host) {
            hosts.push((host, own));
        }
    }
    hosts.sort_by_key(|(h, _)| on_tailscale(h));
    hosts
}

fn on_tailscale(host: &str) -> bool {
    host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.octets()[0] == 100 && a.octets()[1] & 0xC0 == 64)
}

fn known_hosts(cfg: &Config) -> Vec<String> {
    let list = cfg.0.get(key::KNOWN_HOSTS).and_then(Value::as_array);
    list.into_iter().flatten().filter_map(Value::as_str).filter(|h| !h.is_empty() && h.len() <= 100).take(KNOWN_HOSTS).map(String::from).collect()
}

fn remembered(known: &[String], host: &str) -> Vec<String> {
    std::iter::once(host.to_string()).chain(known.iter().filter(|h| *h != host).cloned()).take(KNOWN_HOSTS).collect()
}

fn retry_wait(failures: u32) -> Duration {
    (RECONNECT * (1u32 << failures.min(5))).min(BACKOFF_MAX)
}

fn trouble(failed: &[(String, u16, String)], who: &str) -> String {
    let all = |what: &str| !failed.is_empty() && failed.iter().all(|f| f.2.contains(what));
    let port = failed.first().map_or(0, |f| f.1);
    if all("timed out") {
        if failed.iter().any(|f| on_tailscale(&f.0)) {
            format!("Nothing answered over Tailscale on port {port}. Tailscale's access rules may be blocking it.")
        } else {
            format!("Nothing answered on port {port}. A firewall may be blocking it.")
        }
    } else if all("refused") {
        format!("{who} is not listening on port {port}. Check that Flow is running there.")
    } else {
        String::new()
    }
}

fn slept(wall: Duration, awake: Duration) -> bool {
    wall > awake + Duration::from_secs(5)
}

struct Watch {
    wall: std::time::SystemTime,
    awake: Instant,
    addresses: Vec<std::net::Ipv4Addr>,
}

impl Watch {
    fn new() -> Watch {
        Watch { wall: std::time::SystemTime::now(), awake: Instant::now(), addresses: Watch::now_addresses() }
    }

    fn now_addresses() -> Vec<std::net::Ipv4Addr> {
        discovery::real_addresses()
    }

    fn changed(&mut self) -> bool {
        let next = Watch::new();
        let wall = next.wall.duration_since(self.wall).unwrap_or_default();
        let moved = slept(wall, next.awake.duration_since(self.awake)) || next.addresses != self.addresses;
        *self = next;
        moved
    }
}

fn pause(wait: Duration, running: &AtomicBool, watch: &mut Watch) -> bool {
    let end = Instant::now() + wait;
    while running.load(Ordering::Relaxed) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(LINKED_CHECK));
        if watch.changed() {
            return true;
        }
    }
    false
}

enum Greet {
    Ask,
    Token,
    Unpaired,
    Changed,
}

fn greeting(cfg: &Config, actual: &str) -> Greet {
    let pinned = cfg.str(key::SERVER_FINGERPRINT).to_lowercase();
    if !cfg.str(key::ASKING).is_empty() {
        Greet::Ask
    } else if pinned.is_empty() {
        Greet::Unpaired
    } else if pinned != actual {
        Greet::Changed
    } else {
        Greet::Token
    }
}

fn session(me: &Arc<Shared>, seeker: Option<&Seeker>) -> Result<(), String> {
    let found = seeker.map(|s| s.found(Some("server"))).unwrap_or_default();
    let hosts = find_hosts(&me.cfg(), &found);
    let mut why = String::from("No other computer found yet.");
    let mut failed = Vec::new();
    for (i, (host, port)) in hosts.iter().enumerate() {
        let (stream, actual) = match tls::connect(host, *port, Duration::from_secs(10)) {
            Ok(c) => c,
            Err(e) => {
                failed.push((host.clone(), *port, e.clone()));
                why = e;
                continue;
            }
        };
        // A stranger answering with the paired id must not hide the real computer at the next address.
        if i + 1 < hosts.len() && matches!(greeting(&me.cfg(), &actual), Greet::Changed) {
            why = format!("{host} is not the computer you paired with.");
            continue;
        }
        let done = session_with(me, seeker, stream, host, &actual);
        set_trouble(me, String::new());
        return done;
    }
    let who = Some(me.cfg().str(key::SERVER_NAME)).filter(|n| !n.is_empty()).unwrap_or_else(|| "The other computer".into());
    set_trouble(me, trouble(&failed, &page::plain(&who, 40)));
    Err(why)
}

fn set_trouble(me: &Shared, words: String) {
    if let Ok(mut t) = me.trouble.lock() {
        *t = words;
    }
}

fn session_with(me: &Arc<Shared>, seeker: Option<&Seeker>, mut stream: tls::ClientStream, host: &str, actual: &str) -> Result<(), String> {
    let asking = may_greet(me, seeker, host, actual)?;
    let check = say_hello(me, &mut stream, actual, asking)?;
    let framer = hear_welcome(me, seeker, &mut stream, check, host, actual, asking)?;
    start_link(me, stream, framer)?;
    (me.log)("connected".into());
    publish(me, seeker);
    Ok(())
}

fn may_greet(me: &Shared, seeker: Option<&Seeker>, host: &str, actual: &str) -> Result<bool, String> {
    let greet = greeting(&me.cfg(), actual);
    let already_said = me.identity_changed.swap(matches!(greet, Greet::Changed), Ordering::Relaxed);
    match greet {
        Greet::Ask => Ok(true),
        Greet::Token => Ok(false),
        Greet::Unpaired => Err(format!("This computer is not paired with {host}. Pick it in Flow's settings to pair.")),
        Greet::Changed => {
            publish(me, seeker);
            let who = Some(me.cfg().str(key::SERVER_NAME)).filter(|n| !n.is_empty()).unwrap_or(host.to_string());
            let words = page::identity_changed(&who);
            if !already_said {
                page::tell("Flow", &words);
            }
            Err(words)
        }
    }
}

fn say_hello(me: &Shared, stream: &mut tls::ClientStream, actual: &str, asking: bool) -> Result<Option<pairing::Check>, String> {
    let screens = proto::screens_json(&screen::size(&me.cfg()));
    let me_fp = tls::ensure_cert().unwrap_or_default();
    let mut hello = json!({
        "id": discovery::machine_id(), "name": discovery::machine_name(),
        "width": screens["width"], "height": screens["height"], "screens": screens["screens"], "protocol": proto::VERSION,
        "version": env!("CARGO_PKG_VERSION"),
        "wants": "movement",
        "fingerprint": me_fp,
    });
    let mut check = None;
    if asking {
        let tie = tls::tie(&stream.conn)?;
        let (c, msg) = pairing::start(&me.cfg().str(key::PAIR_CODE), (&discovery::machine_id(), &me_fp), actual, &tie, false);
        hello["asks_to_pair"] = json!(true);
        hello["pake"] = json!(pairing::b64(&msg));
        check = Some(c);
    } else {
        hello["token"] = json!(me.cfg().str(key::TOKEN));
    }
    stream.write_all(&proto::pack_json(proto::HELLO, &hello)).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    Ok(check)
}

fn hear_welcome(
    me: &Shared,
    seeker: Option<&Seeker>,
    stream: &mut tls::ClientStream,
    mut check: Option<pairing::Check>,
    host: &str,
    actual: &str,
    asking: bool,
) -> Result<Framer, String> {
    let refused = "The other computer is not set to accept this one. There, open Flow's settings and pick this computer.";
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut framer = Framer::for_hello();
    loop {
        let frame = tls::read_small(stream, &mut framer, deadline).map_err(|_| refused.to_string())?;
        let Some((kind, body)) = frame else { return Err(refused.into()) };
        match (kind, check.take()) {
            (proto::PAIR, Some(c)) => {
                let said: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let agreed = c.finish(&pairing::unb64(&said["pake"])).filter(|a| a.fits(true, &pairing::unb64(&said["proof"])));
                let Some(agreed) = agreed else {
                    let (fresh, words) = pairing::missed();
                    if let Ok(mut c) = me.cfg.write() {
                        *c = fresh;
                    }
                    page::tell("Flow", &words);
                    publish(me, seeker);
                    return Err(words);
                };
                let mine = json!({"proof": pairing::b64(&agreed.proof(false))});
                stream.write_all(&proto::pack_json(proto::PAIR, &mine)).map_err(|e| e.to_string())?;
                stream.flush().map_err(|e| e.to_string())?;
            }
            (proto::HELLO, None) => {
                accept_hello(me, &body, host, actual);
                if asking {
                    let fresh = config::set_value(key::ASKING, json!(""));
                    let who = Some(fresh.str(key::SERVER_NAME)).filter(|n| !n.is_empty()).unwrap_or(host.to_string());
                    page::tell("Flow", &format!("Paired with {who}. It connects by itself from now on."));
                    if let Ok(mut c) = me.cfg.write() {
                        *c = fresh;
                    }
                }
                break;
            }
            (proto::HELLO, Some(_)) => {
                return Err(format!("{host} runs an older Flow that cannot pair with this one. Update Flow there."));
            }
            (_, c) => check = c,
        }
    }
    Ok(framer)
}

fn start_link(me: &Arc<Shared>, stream: tls::ClientStream, framer: Framer) -> Result<(), String> {
    let (framer, rest) = framer.trusted();

    let tls::ClientStream { conn, sock } = stream;
    let _ = sock.set_read_timeout(None);
    let _ = sock.set_write_timeout(None);
    let (on_me, off_me) = (me.clone(), me.clone());
    let link = Link::start(
        conn.into(),
        sock,
        framer,
        rest,
        move |link, kind, body| dispatch(&on_me, link, kind, body),
        move |why| {
            if let Ok(mut r) = off_me.receiver.lock() {
                r.forget();
            }
            if let Some(remote) = &off_me.remote {
                remote.release_all();
            }
            (off_me.log)(format!("disconnected ({why})"));
        },
    )
    .map_err(|e| e.to_string())?;
    link.touch();
    if let Ok(mut l) = me.link.lock() {
        *l = Some(link);
    }
    Ok(())
}

fn accept_hello(me: &Shared, body: &[u8], host: &str, fingerprint: &str) {
    let info: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let text = |k: &str| info[k].as_str().unwrap_or_default().to_string();
    let mut changed = Vec::new();
    {
        let cfg = me.cfg();
        for (name, value) in [
            (key::TOKEN, text("token")),
            (key::SERVER_HOST, host.to_string()),
            (key::SERVER_FINGERPRINT, fingerprint.to_string()),
            (key::SERVER_ID, text("id")),
            (key::SERVER_NAME, page::plain(&text("name"), 40)),
        ] {
            if !value.is_empty() && cfg.str(name) != value {
                changed.push((name, value));
            }
        }
    }
    let known = known_hosts(&me.cfg());
    if known.first().map(String::as_str) != Some(host) {
        let fresh = config::set_value(key::KNOWN_HOSTS, json!(remembered(&known, host)));
        if let Ok(mut c) = me.cfg.write() {
            *c = fresh;
        }
    }
    let paired = changed.iter().any(|(k, _)| *k == key::TOKEN);
    for (name, value) in changed {
        let fresh = config::set_value(name, json!(value));
        if let Ok(mut c) = me.cfg.write() {
            *c = fresh;
        }
    }
    if paired {
        let who = Some(page::plain(&text("name"), 40)).filter(|n| !n.is_empty()).unwrap_or_else(|| host.to_string());
        (me.log)(format!("paired with {who}"));
    }
}

fn dispatch(me: &Shared, link: &Arc<Link>, kind: u8, body: Vec<u8>) {
    let (clip, share) = {
        let cfg = me.cfg();
        (cfg.bool(key::SHARE_CLIPBOARD), cfg.bool(key::SHARE_FILES))
    };
    match kind {
        proto::INPUT => {
            let events = proto::unpack_events(&body);
            me.crossing.lock().unwrap_or_else(|e| e.into_inner()).input(Instant::now(), travelled(&events));
            replay(me, &events);
        }
        proto::ENTER => {
            let at: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            if let (Some(x), Some(y), Some(remote)) = (at["x"].as_i64(), at["y"].as_i64(), &me.remote) {
                let screens = screen::recent().unwrap_or_else(|| screen::fallback(&me.cfg()));
                remote.place(x as i32, y as i32, &screens);
                *me.crossing.lock().unwrap_or_else(|e| e.into_inner()) = Crossing::entered(Instant::now());
                (me.log)(format!("pointer arrived: placed at ({x}, {y}) among screens {:?}", screens.bounds()));
            }
        }
        proto::LEAVE => {
            let said = std::mem::take(&mut *me.crossing.lock().unwrap_or_else(|e| e.into_inner())).report();
            (me.log)(format!("pointer left after {said}"));
            if let Some(remote) = &me.remote {
                remote.release_all();
            }
        }
        proto::PING => {
            let screens = screen::recent().unwrap_or_else(|| screen::fallback(&me.cfg()));
            link.send(proto::pong(&screens), Urgency::Needed);
        }
        proto::UNLOCK => unlock_asked(me, link, body),
        proto::CLIPBOARD if clip => {
            if let Ok(text) = String::from_utf8(body) {
                clipboard::landed(me.clipboard.get().as_deref(), &me.log, Copied::Text(text));
            }
        }
        proto::PICTURE if clip => {
            clipboard::landed(me.clipboard.get().as_deref(), &me.log, Copied::Picture(body));
        }
        proto::FILE_BEGIN | proto::FILE_PIECE | proto::FILE_END | proto::FILE_ABORT if share => {
            let batch = me.receiver.lock().ok().and_then(|mut r| r.handle(kind, &body, &me.cfg()));
            if let Some(batch) = batch {
                clipboard::landed(me.clipboard.get().as_deref(), &me.log, Copied::Files(batch));
            }
        }
        _ => {}
    }
}

fn unlock_asked(me: &Shared, link: &Arc<Link>, mut body: Vec<u8>) {
    if UNLOCKING.swap(true, Ordering::AcqRel) {
        unlock::wipe_bytes(&mut body);
        link.send(proto::pack_json(proto::UNLOCKED, &Answer::no("Another unlock attempt is still running.").to_json()), Urgency::Needed);
        return;
    }
    let (link, log) = (link.clone(), me.log.clone());
    std::thread::spawn(move || {
        let answer = match String::from_utf8(std::mem::take(&mut body)) {
            Ok(text) => match Pin::new(text) {
                Ok(pin) => unlock::with_pin(&pin),
                Err(words) => Answer::no(words),
            },
            Err(e) => {
                unlock::wipe_bytes(&mut e.into_bytes());
                Answer::no(unlock::NOT_FOUR_DIGITS)
            }
        };
        log(format!("unlock: the other computer asked; {}", if answer.done { "unlocked".to_string() } else { format!("not unlocked: {}", answer.words) }));
        UNLOCKING.store(false, Ordering::Release);
        link.send(proto::pack_json(proto::UNLOCKED, &answer.to_json()), Urgency::Needed);
    });
}

#[derive(Default)]
struct Crossing {
    entered: Option<Instant>,
    last: Option<Instant>,
    first_ms: Option<u128>,
    longest_ms: u128,
    reports: u32,
    points: u64,
}

impl Crossing {
    fn entered(at: Instant) -> Crossing {
        Crossing { entered: Some(at), last: Some(at), ..Crossing::default() }
    }

    fn input(&mut self, at: Instant, points: u64) {
        self.points += points;
        if points == 0 {
            return;
        }
        self.reports += 1;
        if let (Some(entered), Some(last)) = (self.entered, self.last) {
            self.first_ms.get_or_insert_with(|| at.saturating_duration_since(entered).as_millis());
            self.longest_ms = self.longest_ms.max(at.saturating_duration_since(last).as_millis());
        }
        self.last = Some(at);
    }

    fn report(&self) -> String {
        let first = self.first_ms.map_or("never".to_string(), |m| format!("{m} ms"));
        format!("moving {} points here in {} reports, first one {first} after arriving, longest wait between reports {} ms", self.points, self.reports, self.longest_ms)
    }
}

fn travelled(events: &[Event]) -> u64 {
    events.iter().filter(|e| e.0 == proto::EV_REL && (e.1 == proto::REL_X || e.1 == proto::REL_Y)).map(|e| u64::from(e.2.unsigned_abs())).sum()
}

fn replay(me: &Shared, events: &[Event]) {
    if events.is_empty() {
        return;
    }
    let Some(remote) = &me.remote else { return };
    remote.emit(events);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(cfg: &Config, found: &[Value]) -> Vec<String> {
        find_hosts(cfg, found).into_iter().map(|(h, _)| h).collect()
    }

    #[test]
    fn the_local_network_is_tried_before_tailscale_and_every_known_address_is_kept() {
        let mut cfg = Config(config::defaults());
        cfg.set(key::ADDRESS, json!("100.64.0.7"));
        cfg.set(key::SERVER_HOST, json!("100.64.0.7"));
        cfg.set(key::KNOWN_HOSTS, json!(["100.64.0.7", "192.168.68.101", "desk.example.com"]));
        assert_eq!(hosts(&cfg, &[]), ["192.168.68.101", "desk.example.com", "100.64.0.7"]);
    }

    #[test]
    fn a_remembered_address_moves_to_the_front_once_and_only_a_few_are_kept() {
        let known: Vec<String> = (1..=6).map(|n| format!("10.0.0.{n}")).collect();
        let next = remembered(&known, "10.0.0.4");
        assert_eq!(next.len(), 6);
        assert_eq!(&next[..2], ["10.0.0.4", "10.0.0.1"]);
        assert_eq!(remembered(&known, "10.0.0.9").len(), 6);
    }

    #[test]
    fn the_wait_between_tries_grows_and_stops_at_a_minute() {
        assert_eq!(retry_wait(0), Duration::from_secs(3));
        assert_eq!(retry_wait(2), Duration::from_secs(12));
        assert_eq!(retry_wait(5), Duration::from_secs(60));
        assert_eq!(retry_wait(500), Duration::from_secs(60));
    }

    #[test]
    fn a_sleep_is_told_from_the_clock_running_on_while_awake_time_did_not() {
        assert!(slept(Duration::from_secs(900), Duration::from_secs(2)));
        assert!(!slept(Duration::from_secs(3), Duration::from_secs(2)));
    }

    #[test]
    fn nothing_answering_over_tailscale_says_its_access_rules_may_block_the_port() {
        let timed = |h: &str| (h.to_string(), 24810, "connection timed out".to_string());
        let said = trouble(&[timed("192.168.68.101"), timed("100.64.0.7")], "desktop");
        assert!(said.contains("Tailscale's access rules") && said.contains("24810"), "{said}");
        assert!(trouble(&[timed("192.168.68.101")], "desktop").contains("firewall"));
        let refused = [("10.0.0.2".to_string(), 24810, "Connection refused".to_string())];
        assert!(trouble(&refused, "desktop").contains("not listening"));
        assert_eq!(trouble(&[], "desktop"), "");
    }

    #[test]
    fn the_distance_moved_counts_only_the_pointer_and_ignores_direction() {
        assert_eq!(travelled(&[(proto::EV_REL, proto::REL_X, -3), (proto::EV_REL, proto::REL_Y, 4), (crate::proto::EV_KEY, 30, 1)]), 7);
        assert_eq!(travelled(&[]), 0);
    }

    #[test]
    fn a_visit_says_how_soon_the_first_move_came_and_the_longest_wait() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut c = Crossing::entered(start);
        c.input(at(300), 5);
        c.input(at(350), 0);
        c.input(at(400), 7);
        c.input(at(1000), 2);
        let r = c.report();
        assert!(r.contains("14 points"), "{r}");
        assert!(r.contains("in 3 reports"), "{r}");
        assert!(r.contains("first one 300 ms after arriving"), "{r}");
        assert!(r.contains("longest wait between reports 600 ms"), "{r}");
        assert!(Crossing::default().report().contains("first one never"));
    }

    #[test]
    fn the_typed_address_and_the_last_one_used_are_both_tried_local_network_first() {
        let mut cfg = Config(config::defaults());
        assert!(hosts(&cfg, &[]).is_empty());
        cfg.set(key::SERVER_HOST, json!("192.168.1.20"));
        assert_eq!(hosts(&cfg, &[]), ["192.168.1.20"]);
        cfg.set(key::ADDRESS, json!("172.16.0.7"));
        assert_eq!(hosts(&cfg, &[]), ["172.16.0.7", "192.168.1.20"]);
        cfg.set(key::ADDRESS, json!("100.64.0.7"));
        assert_eq!(hosts(&cfg, &[]), ["192.168.1.20", "100.64.0.7"]);
    }

    #[test]
    fn a_stranger_using_the_paired_id_does_not_hide_the_real_computer() {
        let mut cfg = Config(config::defaults());
        cfg.set(key::SERVER_ID, json!("desk1"));
        cfg.set(key::SERVER_HOST, json!("192.168.1.20"));
        let found = [
            json!({"id": "desk1", "host": "192.168.1.66"}),
            json!({"id": "desk1", "host": "192.168.1.20"}),
            json!({"id": "other", "host": "192.168.1.30"}),
        ];
        assert_eq!(hosts(&cfg, &found), ["192.168.1.66", "192.168.1.20"]);
        cfg.set(key::SERVER_ID, json!(""));
        assert_eq!(hosts(&cfg, &found[2..]), ["192.168.1.30", "192.168.1.20"]);
    }

    #[test]
    fn the_token_goes_only_to_the_computer_pinned() {
        let mut cfg = Config(serde_json::Map::new());
        assert!(matches!(greeting(&cfg, "aa"), Greet::Unpaired));
        cfg.set(key::SERVER_FINGERPRINT, json!("AA"));
        assert!(matches!(greeting(&cfg, "aa"), Greet::Token));
        assert!(matches!(greeting(&cfg, "bb"), Greet::Changed));
        cfg.set(key::ASKING, json!("desk1"));
        assert!(matches!(greeting(&cfg, "bb"), Greet::Ask));
    }

    #[test]
    fn a_changed_identity_is_refused_and_said_until_the_real_one_returns() {
        let _home = crate::config::tests::TestHome::new();
        let mut cfg = config::load();
        cfg.set(key::SERVER_FINGERPRINT, json!("aa"));
        cfg.set(key::SERVER_NAME, json!("Desk"));
        let log: Log = Arc::new(|_| {});
        let me = Shared {
            cfg: RwLock::new(cfg),
            log: log.clone(),
            link: Mutex::new(None),
            remote: None,
            receiver: Mutex::new(files::Receiver::new(log.clone())),
            clipboard: clipboard::Watcher::new(mpsc::channel().0, &log),
            identity_changed: AtomicBool::new(false),
            trouble: Mutex::new(String::new()),
            crossing: Mutex::new(Crossing::default()),
        };
        assert!(may_greet(&me, None, "10.0.0.2", "bb").unwrap_err().contains("Desk is not the computer it was"));
        assert_eq!(me.cfg().str(key::SERVER_FINGERPRINT), "aa");
        assert_eq!(crate::status::read()[status::key::IDENTITY_CHANGED], true);
        publish(&me, None);
        assert_eq!(crate::status::read()[status::key::IDENTITY_CHANGED], true);
        assert!(!may_greet(&me, None, "10.0.0.2", "aa").unwrap());
        publish(&me, None);
        assert_eq!(crate::status::read()[status::key::IDENTITY_CHANGED], false);
    }
}
