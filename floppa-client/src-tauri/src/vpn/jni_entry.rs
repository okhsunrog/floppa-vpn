//! JNI entry points for the `:vpn` process — the process that owns the tunnel *and* the actor.
//!
//! Everything about a tunnel is decided here now: the intent, the status, the ladder, the reconnect
//! budget, the config store. The UI process holds a socket to this one and nothing else. That is
//! the whole point of the move: Android freezes the UI process in the background, so an actor
//! living there could not reconnect a tunnel that died while the phone was in a pocket, and could
//! not even watch one.
//!
//! What is left for Kotlin is what only Kotlin can do — say whether the app holds VPN consent, turn
//! a TUN spec into a file descriptor, and own the foreground notification — and each of those is
//! one call in one direction:
//!
//! ```text
//!   Kotlin  →  nativeInit            the process is up; boot the actor
//!           →  nativeSetTunFd        establish() succeeded, here is the descriptor
//!           →  nativeReportStartError establish() failed, here is why
//!           →  nativeNetworkChanged  the default network moved under a running tunnel
//!           →  nativeLinkChanged     the device gained or lost a network altogether
//!           →  nativeLinkUnwatched   nobody is watching the network any more
//!           →  nativeVpnModeChanged  whether the system runs us always-on, and under lockdown
//!           →  nativeSystemStart     the system wants a tunnel (always-on, boot, lockdown)
//!           →  nativeAdbStart        a shell wants a tunnel, with split rules of its own
//!           →  nativeServiceGone     this service instance is being destroyed
//!   Rust    →  hasConsent()          may we run a VPN at all?
//!           →  startGeneration()     establish a TUN for this generation
//!           →  setConnected()        what the notification should say
//!           →  shutdownService()     drop the notification and stop
//!           →  protectSocket()       keep the tunnel's own socket out of the tunnel
//!           →  resolveOnUnderlyingNetwork()  DNS on the network under the tunnel, not through it
//! ```

use super::service_state::ServiceRegistry;
use super::tunnel::{self, TunnelManager};
use crate::vpn::actor::handle::{IntentRequest, TunnelHandle};
use crate::vpn::actor::types::{Link, Phase, SystemVpnMode, TunnelParams};
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint, jlong};
use jni::{Env, EnvUnowned, JavaVM};
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex, OnceLock};
use tracing::{debug, error, info, warn};

/// What a JNI entry point can fail with.
///
/// `nativeInit` resolves these into a `java.lang.RuntimeException`, so Kotlin sees a boot that
/// failed as a thrown exception rather than as a call that returned normally.
#[derive(Debug, thiserror::Error)]
enum EntryError {
    #[error(transparent)]
    Jni(#[from] jni::errors::Error),
    #[error("a global lock in the :vpn process is poisoned")]
    Poisoned,
    #[error("failed to start the actor's socket: {0}")]
    ServerStart(String),
    #[error("failed to initialize tunnel owner: {0}")]
    ActorStart(String),
    #[error("the :vpn process has not been initialised")]
    NotBooted,
    #[error("generation {0} is not the one being served")]
    WrongGeneration(u64),
    #[error("service underlay: {0}")]
    Underlay(&'static str),
}

static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();
/// The live `VpnService` instance. A `Mutex` rather than a `OnceLock`: the process outlives the
/// service instances inside it, and each new one replaces the reference.
static VPN_SERVICE_REF: Mutex<Option<jni::objects::Global<JObject<'static>>>> = Mutex::new(None);
static TOKIO_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// Everything the boot builds, kept together so that "the process is up" is one check rather than
/// four that can disagree.
struct Booted {
    actor: TunnelHandle,
    services: Arc<ServiceRegistry>,
    tunnel_manager: Arc<TunnelManager>,
}

static BOOTED: OnceLock<Booted> = OnceLock::new();
static RPC_HANDLE: Mutex<Option<crate::vpn::rpc_server::RpcServerHandle>> = Mutex::new(None);

fn booted() -> Result<&'static Booted, EntryError> {
    BOOTED.get().ok_or(EntryError::NotBooted)
}

fn runtime() -> &'static tokio::runtime::Runtime {
    TOKIO_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("the :vpn process cannot run without a runtime")
    })
}

/// Log whatever a JNI entry point that returns nothing to Java ended with.
///
/// `with_env` already catches panics — unwinding across the JNI boundary aborts the process — so
/// what is left is to say what happened instead of discarding it.
fn log_outcome<T>(entry: &str, outcome: jni::Outcome<T, EntryError>) {
    match outcome {
        jni::Outcome::Ok(_) => {}
        jni::Outcome::Err(e) => error!("{entry} failed: {e}"),
        jni::Outcome::Panic(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_string());
            error!("{entry} panicked: {msg}");
        }
    }
}

// ------------------------------------------------------------------ calls into the service

/// Run `call` against the live service instance.
fn with_service<T>(
    what: &str,
    call: impl FnOnce(&mut Env<'_>, &JObject<'static>) -> Result<T, jni::errors::Error>,
) -> Result<T, String> {
    let vm = JAVA_VM.get().ok_or("the JavaVM is not set")?;
    let guard = VPN_SERVICE_REF
        .lock()
        .map_err(|_| "the service reference is poisoned".to_string())?;
    let service = guard
        .as_ref()
        .ok_or_else(|| format!("{what}: there is no VPN service to ask"))?;
    let service = service.as_ref();
    vm.attach_current_thread(|env| call(env, service))
        .map_err(|e| format!("{what}: {e}"))
}

/// Protect a socket with `VpnService.protect()`, so the tunnel's own traffic bypasses the tunnel.
///
/// Called from the UDP factory on every bind — including the rebind a network change triggers.
fn protect_socket_jni(fd: RawFd) -> bool {
    let protected = with_service("protectSocket", |env, service| {
        env.call_method(
            service,
            jni::jni_str!("protectSocket"),
            jni::jni_sig!("(I)Z"),
            &[fd.into()],
        )?
        .z()
    });
    match protected {
        Ok(true) => {
            debug!("protected socket fd {fd}");
            true
        }
        Ok(false) => {
            warn!("VpnService.protect() refused fd {fd}");
            false
        }
        Err(e) => {
            error!("could not protect fd {fd}: {e}");
            false
        }
    }
}

/// Whether the app already holds VPN consent.
///
/// A question, not a dialog: only an activity can show one, and this process has none.
pub fn has_vpn_consent() -> Result<bool, String> {
    with_service("hasConsent", |env, service| {
        env.call_method(
            service,
            jni::jni_str!("hasConsent"),
            jni::jni_sig!("()Z"),
            &[],
        )?
        .z()
    })
}

/// Ask the service to establish a TUN for `generation`.
///
/// Returns as soon as the request is placed. The descriptor comes back asynchronously through
/// `nativeSetTunFd`, and a failure through `nativeReportStartError` — which is what lets the ladder
/// tell "still coming up" from "failed, and here is why" instead of waiting out a timeout.
pub fn start_generation(plan: &str, generation: u64) -> Result<(), String> {
    let plan = plan.to_string();
    with_service("startGeneration", |env, service| {
        let plan = env.new_string(&plan)?;
        env.call_method(
            service,
            jni::jni_str!("startGeneration"),
            jni::jni_sig!("(Ljava/lang/String;J)V"),
            &[(&plan).into(), (generation as jlong).into()],
        )?;
        Ok(())
    })
}

/// Resolve `host` on the network under the tunnel, rather than through it.
///
/// `Ok(None)` is "the service cannot answer that" — no network recorded, or the name did not
/// resolve on it — and the caller falls back to the system resolver. Blocking: the Kotlin side does
/// DNS on the calling thread, so callers hand this to a blocking pool.
pub fn resolve_on_underlying(host: &str) -> Result<Option<String>, String> {
    let host = host.to_string();
    with_service("resolveOnUnderlyingNetwork", |env, service| {
        let host = env.new_string(&host)?;
        let answer = env
            .call_method(
                service,
                jni::jni_str!("resolveOnUnderlyingNetwork"),
                jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
                &[(&host).into()],
            )?
            .l()?;
        if answer.is_null() {
            return Ok(None);
        }
        let answer = env.cast_local::<JString>(answer)?;
        Ok(Some(answer.mutf8_chars(env)?.to_string()))
    })
}

/// Stop the service: notification, descriptor and started lifecycle all go together.
pub fn stop_vpn_service() {
    match with_service("shutdownService", |env, service| {
        env.call_method(
            service,
            jni::jni_str!("shutdownService"),
            jni::jni_sig!("()V"),
            &[],
        )?;
        Ok(())
    }) {
        Ok(()) => info!("asked the VPN service to shut down"),
        Err(e) => warn!("could not ask the VPN service to shut down: {e}"),
    }
}

/// Tell the service where the actor has got to.
///
/// Best-effort: a failure here costs a stale notification line, never the tunnel.
pub fn set_service_state(busy: bool, connected: bool) {
    if let Err(e) = with_service("setState", |env, service| {
        env.call_method(
            service,
            jni::jni_str!("setState"),
            jni::jni_sig!("(ZZ)V"),
            &[busy.into(), connected.into()],
        )?;
        Ok(())
    }) {
        debug!("could not tell the service the actor's phase: {e}");
    }
}

/// Bridges shoes-lite's SocketProtector trait to `VpnService.protect()`.
struct ShoesSocketProtector;

impl shoes_lite::tun::SocketProtector for ShoesSocketProtector {
    fn protect(&self, fd: RawFd) -> std::io::Result<()> {
        if protect_socket_jni(fd) {
            Ok(())
        } else {
            Err(std::io::Error::other("VpnService.protect() failed"))
        }
    }
}

// ------------------------------------------------------------------------ entry points

/// Called from `FloppaVpnService.onCreate()`, for every service instance.
///
/// The first call boots the process: logging, the tunnel manager, the actor, and the socket the UI
/// reaches it through. Later calls only refresh the service reference — the process outlives its
/// service instances, and the actor outlives both.
///
/// `data_dir` is where the config store, the journal and the socket live. It is passed in because
/// this process has no Tauri to resolve it, and it is the same directory the UI process uses.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeInit<'local>(
    mut env: EnvUnowned<'local>,
    this: JObject<'local>,
    log_dir: JString<'local>,
    data_dir: JString<'local>,
) {
    env.with_env(|env: &mut Env<'local>| -> Result<(), EntryError> {
        if JAVA_VM.get().is_none() {
            let vm = env.get_java_vm()?;
            let _ = JAVA_VM.set(vm);
        }
        // Refreshed on every instance: a reference to a destroyed service protects no sockets and
        // shows no notifications.
        let global_ref = env.new_global_ref(this)?;
        *VPN_SERVICE_REF.lock().map_err(|_| EntryError::Poisoned)? = Some(global_ref);

        if BOOTED.get().is_some() {
            debug!("nativeInit: a new service instance in an already-running :vpn process");
            return Ok(());
        }

        let log_dir: String = log_dir.mutf8_chars(env)?.to_string();
        let data_dir: String = data_dir.mutf8_chars(env)?.to_string();
        crate::logging::init_tracing(
            std::path::Path::new(&log_dir),
            crate::logging::LogProcess::Vpn,
        );
        super::diagnostics::init(
            std::path::Path::new(&data_dir),
            super::diagnostics::Role::Vpn,
        );

        // Everything the actor persists — configs, the rollback journal — goes here, which is the
        // same directory the UI process reads.
        let dir = std::path::PathBuf::from(&data_dir);
        crate::vpn::config::init_config_dir(dir.clone());

        tunnel::set_socket_protect_callback(protect_socket_jni);
        shoes_lite::api::set_socket_protector(Arc::new(ShoesSocketProtector));

        let runtime = runtime();
        let _enter = runtime.enter();

        let tunnel_manager = TunnelManager::new();
        let services = Arc::new(ServiceRegistry::default());
        let backend: Arc<dyn crate::vpn::backend::VpnBackend> =
            Arc::new(crate::vpn::backend::AndroidServiceBackend::new(
                tunnel_manager.clone(),
                services.clone(),
            ));
        let platform = Arc::new(crate::vpn::platform::PlatformImpl::new());
        let journal = Some(crate::vpn::rollback::Journal::new(
            crate::vpn::rollback::Journal::default_path(&dir),
        ));
        let host = Arc::new(crate::vpn::host::service::JniServiceHost::new(
            services.clone(),
        ));
        let spawn: crate::vpn::actor::Spawn = {
            let handle = runtime.handle().clone();
            Arc::new(move |task| {
                handle.spawn(task);
            })
        };

        let boot_id = with_service("bootCount", |env, service| {
            env.call_method(
                service,
                jni::jni_str!("bootCount"),
                jni::jni_sig!("()I"),
                &[],
            )?
            .i()
        })
        .ok()
        .filter(|count| *count >= 0)
        .map(|count| format!("android-boot-{count}"));
        let actor = runtime
            .block_on(crate::vpn::actor::TunnelActor::spawn(
                backend,
                platform,
                journal,
                spawn.clone(),
                crate::vpn::actor::deployment::Deployment {
                    boot_id,
                    ..Default::default()
                },
                host.clone(),
            ))
            .map_err(EntryError::ActorStart)?;

        // This process is the one that can reach the server with the app closed, so it is the one
        // that repairs a peer the server has deleted. Started here and nowhere else: the UI holds
        // a handle to this same actor, and a watcher there would race this one for the same peer.
        crate::provision::watcher::watch(actor.clone(), spawn, env!("CARGO_PKG_VERSION"));

        // The service follows the actor's phase, and nothing else writes it.
        //
        // Two things hang off this. The notification is the only UI a tunnel has while the app is
        // closed, so what it says comes from the one place that knows what is true. And a service
        // that is foreground with nothing running is a notification over an empty promise: when
        // the actor settles at Disconnected — a connect that failed before anything started, a
        // Down, a cycle that gave up — the service stands down. It is a no-op unless the service
        // actually is foreground, which is what keeps the very first Disconnected of a freshly
        // booted process from stopping a service the UI has merely bound.
        {
            let mut states = actor.states();
            runtime.spawn(async move {
                let mut said = None;
                // Whether there has been anything to stand down *from*. A freshly booted actor
                // publishes Disconnected as soon as it has looked at the world, and on a cold
                // start by the system that lands in the middle of the start it was booted for —
                // so a stand-down on the plain state, rather than on work ending, told the service
                // to stop while it was still coming up. It survived by luck; this is the fix.
                let mut worked = false;
                while states.changed().await.is_ok() {
                    let phase = states.borrow().phase;
                    if matches!(
                        phase,
                        Phase::Disconnected | Phase::Failed | Phase::NeedsAttention
                    ) {
                        if worked {
                            worked = false;
                            said = None;
                            stop_vpn_service();
                        }
                        continue;
                    }
                    // Unknown is "nothing has been observed yet", which is not work either.
                    worked |= phase != Phase::Unknown;
                    let now = (phase.is_busy(), phase == Phase::Connected);
                    if said != Some(now) {
                        said = Some(now);
                        set_service_state(now.0, now.1);
                    }
                }
            });
        }

        let socket = dir.join(crate::vpn::rpc::SOCKET_NAME);
        // No session sink: here the UI and this process are one uid and read the same
        // `server-session.json` directly, so there is nothing to carry across the socket. A UI
        // that asked anyway is told `NotKept` rather than quietly succeeding.
        let handle = crate::vpn::rpc_server::serve(&socket.to_string_lossy(), actor.clone(), None)
            .map_err(EntryError::ServerStart)?;
        *RPC_HANDLE.lock().map_err(|_| EntryError::Poisoned)? = Some(handle);

        let _ = BOOTED.set(Booted {
            actor,
            services,
            tunnel_manager,
        });
        info!("nativeInit: the :vpn process is up and the actor is serving");
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

/// `VpnService.Builder.establish()` succeeded: hand the descriptor to the generation that asked.
///
/// Throws when that generation is not the one being served, so a descriptor from a start that has
/// since been superseded is never adopted by the one that replaced it.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeSetTunFd<'local>(
    mut env: EnvUnowned<'local>,
    this: JObject<'local>,
    generation: jlong,
    tun_fd: jint,
) {
    env.with_env(|env: &mut Env<'local>| -> Result<(), EntryError> {
        let generation = generation as u64;
        let service = booted()?
            .services
            .serving(generation)
            .ok_or(EntryError::WrongGeneration(generation))?;
        // Capture this exact Java service instance. A later nativeInit cannot
        // redirect an older session's socket preparation into its replacement.
        let instance = env.new_global_ref(this)?;
        let underlay = crate::vpn::underlay::ServiceUnderlay::new(&service, move |fd| {
            let vm = JAVA_VM
                .get()
                .ok_or_else(|| std::io::Error::other("JavaVM unavailable"))?;
            let protected = vm
                .attach_current_thread(|env| {
                    env.call_method(
                        instance.as_ref(),
                        jni::jni_str!("prepareFoldfinSocket"),
                        jni::jni_sig!("(IJ)Z"),
                        &[fd.into(), (generation as jlong).into()],
                    )?
                    .z()
                })
                .map_err(std::io::Error::other)?;
            if protected {
                Ok(())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "service refused Foldfin socket preparation",
                ))
            }
        });
        service
            .set_underlay(Arc::new(underlay))
            .map_err(EntryError::Underlay)?;
        service.set_fd(tun_fd as RawFd);
        info!("nativeSetTunFd: generation {generation} holds fd {tun_fd}");
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

/// `establish()` — or anything between the request and the descriptor — failed. Record why, so the
/// ladder gets a reason on its next look instead of waiting out its budget.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeReportStartError<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    generation: jlong,
    message: JString<'local>,
) {
    let outcome = env.with_env(|env: &mut Env<'local>| -> Result<(), EntryError> {
        let message: String = message.mutf8_chars(env)?.to_string();
        let generation = generation as u64;
        error!("generation {generation} could not establish a TUN: {message}");
        booted()?
            .services
            .serving(generation)
            .ok_or(EntryError::WrongGeneration(generation))?
            .set_error(message);
        Ok(())
    });
    log_outcome("nativeReportStartError", outcome.into_outcome());
}

/// The phone's default network changed under a running tunnel: rebind its socket in place.
///
/// The one recovery that belongs here rather than in the actor. The tunnel, its descriptor and its
/// routes are all still right, and only the socket underneath is bound to a network that no longer
/// exists — so this is a reflex, not a decision, and it cannot fight the actor over what should be
/// running. The actor's own recovery starts a whole cycle and is minutes away; this is a round trip.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeNetworkChanged<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    generation: jlong,
) {
    let outcome = env.with_env(|_env: &mut Env<'local>| -> Result<(), EntryError> {
        let generation = generation as u64;
        let booted = booted()?;
        if booted.services.serving(generation).is_none() {
            return Err(EntryError::WrongGeneration(generation));
        }
        info!("the network moved under generation {generation}; rebinding");
        let manager = booted.tunnel_manager.clone();
        runtime().spawn(async move {
            match manager.notify_network_changed_for(generation).await {
                Ok(()) => info!("the tunnel processed the network change"),
                Err(e) => warn!("could not rebind the tunnel after the network changed: {e}"),
            }
        });
        Ok(())
    });
    log_outcome("nativeNetworkChanged", outcome.into_outcome());
}

/// The device gained or lost its network entirely.
///
/// The sibling of the rebind above, and the difference between them is the difference between a
/// roam and an outage. A roam leaves a network to move onto, and is fixed in a round trip without
/// telling the actor anything. An outage leaves nothing, and is the actor's business precisely
/// because there is nothing to do but wait: it parks whatever cycle it is running rather than
/// spending its reconnect budget proving, three protocols at a time, that a phone in a lift has no
/// internet.
///
/// No generation. It is a fact about the phone, and it matters most when no tunnel exists at all —
/// which is exactly when a generation would have nothing to name.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeLinkChanged<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    online: jboolean,
) {
    let outcome = env.with_env(|_env: &mut Env<'local>| -> Result<(), EntryError> {
        let link = if online { Link::Online } else { Link::Offline };
        let actor = booted()?.actor.clone();
        // Spawned rather than tried: a report dropped because the actor's queue was momentarily
        // full is not a lost notification, it is a cycle left parked on a network that has come
        // back. This one has to arrive.
        runtime().spawn(async move { actor.report_link(link).await });
        Ok(())
    });
    log_outcome("nativeLinkChanged", outcome.into_outcome());
}

/// The watch has stopped, so the last report should no longer be believed.
///
/// `Offline` is a live report and only useful while somebody is keeping it true. A service
/// instance that goes away takes its callback with it, and leaving the actor holding that
/// verdict would park the next connect for ever on the last thing a watcher said before it
/// stopped watching. `Unknown` gates nothing, which is precisely what "nobody is looking" should
/// do.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeLinkUnwatched<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) {
    let outcome = env.with_env(|_env: &mut Env<'local>| -> Result<(), EntryError> {
        let actor = booted()?.actor.clone();
        runtime().spawn(async move { actor.report_link(Link::Unknown).await });
        Ok(())
    });
    log_outcome("nativeLinkUnwatched", outcome.into_outcome());
}

/// How the system is running this VPN: always-on, lockdown with it, or neither.
///
/// Display only — nothing in the decision table reads it. What it buys is the one thing a person
/// cannot find out from the app otherwise: under lockdown, disconnecting leaves the device with no
/// network at all, and until now nothing said so before they pressed the button.
///
/// Note what this is *not*. Both facts come from `isCallerCurrentAlwaysOnVpnApp` and its lockdown
/// twin, which ask the system whether *this app is configured* as the always-on VPN — the same
/// answer whoever asked for the start in front of it. Which principal issued a given start is
/// still read from the start intent, and `nativeSystemStart` still trusts that reading: an
/// unflagged start with always-on switched off is a `START_STICKY` restart after the process died,
/// and raising the intent there is crash recovery worth keeping.
///
/// `known` is the whole reason this takes three booleans. `isCallerCurrentAlwaysOnVpnApp` is
/// `getVpnIfOwner() != null && vpn.getAlwaysOn()`, and there is no owner until `establish()` has
/// run — so before a tunnel exists both queries answer `false`, meaning "you are not the owner"
/// rather than "always-on is off". Kotlin says which of the two it is; collapsing them is how the
/// first build of this reported `Off` from a service the system had started for always-on.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeVpnModeChanged<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    known: jboolean,
    always_on: jboolean,
    lockdown: jboolean,
) {
    let outcome = env.with_env(|_env: &mut Env<'local>| -> Result<(), EntryError> {
        let mode = if known {
            SystemVpnMode::new(always_on, lockdown)
        } else {
            SystemVpnMode::Unknown
        };
        let actor = booted()?.actor.clone();
        runtime().spawn(async move { actor.report_vpn_mode(mode).await });
        Ok(())
    });
    log_outcome("nativeVpnModeChanged", outcome.into_outcome());
}

/// The system asked for a tunnel with nobody watching: always-on, boot, or a lockdown restore.
///
/// The second principal. The user's intent lives in the actor and persists across restarts, but
/// the system can want a tunnel when that intent says Down — the always-on toggle is the system's
/// decision, not the app's, and an app that fights it produces a restart loop. So a start the
/// system issued raises the intent to Up, from the order and rules the last connect recorded.
///
/// A wipe is what beats it, and it does so by leaving nothing behind rather than by any flag on
/// the intent: `clear_configs` empties the store and removes the autostart bundle, so this finds
/// nothing to raise an intent from and stops the service instead.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeSystemStart<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) {
    let outcome = env.with_env(|_env: &mut Env<'local>| -> Result<(), EntryError> {
        raise_last_intent("the system", None)
    });
    log_outcome("nativeSystemStart", outcome.into_outcome());
}

/// A shell asked for a tunnel, with split rules of its own.
///
/// The third principal, and the narrowest: it can only ask for what the last connect already
/// proved — the protocols come from the same bundle a system start reads — with the split rules
/// replaced. Those rules are not a *setting*: the app's own are in its WebView's storage, which
/// this process cannot see and does not try to, so the next connect made from the app applies the
/// app's again. What a shell sets holds for the tunnel it starts, and for the system starts that
/// rebuild it afterwards, because a successful connect records what it connected with.
///
/// `params_json` is a `TunnelParams`, already validated by [`AdbControlReceiver`] on the Kotlin
/// side; parsing it here is the second check, and a failure refuses the start rather than falling
/// back to the recorded rules — a test that asked for one set of rules and silently got another is
/// worse than one that did not start.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeAdbStart<'local>(
    mut env: EnvUnowned<'local>,
    _this: JObject<'local>,
    params_json: JString<'local>,
) {
    let outcome = env.with_env(|env: &mut Env<'local>| -> Result<(), EntryError> {
        let json: String = params_json.mutf8_chars(env)?.to_string();
        let params: TunnelParams = match serde_json::from_str(&json) {
            Ok(params) => params,
            Err(e) => {
                error!("a shell asked for a tunnel with split rules that do not parse: {e}");
                stop_vpn_service();
                return Ok(());
            }
        };
        // Normalised the way every other caller's are, so "the same tunnel" stays a comparison of
        // rules rather than of the order they were typed in.
        let allow_lan = params.allow_lan;
        let private_routes = params.private_routes;
        let params = TunnelParams::new(params.split_mode, params.apps)
            .with_allow_lan(allow_lan)
            .with_private_routes(private_routes);
        raise_last_intent("a shell", Some(params))
    });
    log_outcome("nativeAdbStart", outcome.into_outcome());
}

/// Raise the intent the last successful connect recorded, optionally with other split rules.
///
/// Nothing recorded means nothing to raise: the service stops instead, which is what makes a wipe
/// beat every autonomous start without any flag on the intent.
fn raise_last_intent(who: &'static str, params: Option<TunnelParams>) -> Result<(), EntryError> {
    let actor = booted()?.actor.clone();
    let Some(mut request) = crate::vpn::autostart::last_intent() else {
        info!("{who} asked for a tunnel, but nothing has been connected yet");
        stop_vpn_service();
        return Ok(());
    };
    info!("{who} asked for a tunnel; raising the intent");
    runtime().spawn(async move {
        if let Some(params) = params {
            let state = match actor.get_settings().await {
                Ok(state) => state,
                Err(e) => {
                    error!("settings unavailable: {e}");
                    stop_vpn_service();
                    return;
                }
            };
            let order = match state.document.settings.protocols.plan(
                &actor.snapshot().configs.available,
                crate::vpn::settings::ConnectReason::User,
            ) {
                Ok(order) => order,
                Err(e) => {
                    error!("no usable configuration: {e}");
                    stop_vpn_service();
                    return;
                }
            };
            request = IntentRequest::Up { order, params };
        }

        match actor.set_intent(request).await {
            Ok(accepted) => info!(epoch = %accepted.epoch, "{who}'s request was accepted"),
            Err(e) => {
                error!("{who}'s request was refused: {e}");
                stop_vpn_service();
            }
        }
    });
    Ok(())
}

/// This service instance is being destroyed — `onDestroy` or `onRevoke`.
///
/// Only its own generation is ended: service instances share this process and their teardown is
/// asynchronous, so a dying instance's callback routinely arrives after the next one has started.
/// Ending the wrong one killed the tunnel that had just replaced it.
///
/// The tunnel goes with the descriptor, because the descriptor goes with the service. What the
/// actor does about that is the actor's business: it observes a tunnel that is no longer running
/// and decides, exactly as it would for a tunnel that died any other way.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeServiceGone<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    generation: jlong,
) {
    let outcome = env.with_env(|_env: &mut Env<'local>| -> Result<(), EntryError> {
        let generation = generation as u64;
        let booted = booted()?;
        if !booted.services.end(generation) {
            info!("nativeServiceGone: generation {generation} is not the one being served");
            return Ok(());
        }
        info!("nativeServiceGone: generation {generation} is gone; stopping its tunnel");
        let manager = booted.tunnel_manager.clone();
        runtime().spawn(async move {
            if let Err(e) = manager.stop().await {
                warn!("could not stop the tunnel of a service that went away: {e}");
            }
        });
        Ok(())
    });
    log_outcome("nativeServiceGone", outcome.into_outcome());
}

/// Ask the actor to go down and stay down, from Kotlin's stop action.
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeRequestStop<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
) {
    let outcome = env.with_env(|_env: &mut Env<'local>| -> Result<(), EntryError> {
        let actor = booted()?.actor.clone();
        runtime().spawn(async move {
            if let Err(e) = actor.set_intent(IntentRequest::Down).await {
                warn!("the stop request was refused: {e}");
            }
        });
        Ok(())
    });
    log_outcome("nativeRequestStop", outcome.into_outcome());
}

/// Receives the non-VPN Network handle separately in each process.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_okhsunrog_floppavpn_vpn_NetworkTransport_nativeSetNetwork(
    _env: EnvUnowned<'_>,
    _class: jni::objects::JObject,
    handle: jni::sys::jlong,
) {
    floppa_net::android::set_network(handle as u64);
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeUnderlay(
    _env: EnvUnowned<'_>,
    _class: JClass<'_>,
    kind: jint,
    metered: jboolean,
    validated: jboolean,
    api: jint,
) {
    super::diagnostics::network(kind, metered, validated, api as u32);
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeResourceInterval(
    _env: EnvUnowned<'_>,
    _class: JClass<'_>,
) -> jint {
    super::diagnostics::resource_interval() as jint
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_FloppaVpnService_nativeResources(
    _env: EnvUnowned<'_>,
    _class: JClass<'_>,
    cpu_ms: jlong,
    battery_percent: jint,
    charge_uah: jlong,
    charging: jboolean,
    screen_on: jboolean,
    doze: jboolean,
    thermal: jint,
) {
    runtime().spawn_blocking(move || {
        super::diagnostics::resources(super::diagnostics::DeviceSample {
            cpu_ms: cpu_ms as u64,
            battery_percent,
            charge_uah,
            charging,
            screen_on,
            doze,
            thermal,
        })
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_ProcessHistory_nativeExit(
    _env: EnvUnowned<'_>,
    _class: JClass<'_>,
    at: jlong,
    vpn: jboolean,
    reason: jint,
    status: jint,
) {
    let reason = match reason {
        1 => "self_exit",
        2 => "signal",
        3 => "low_memory",
        4 => "exception",
        5 => "native_crash",
        6 => "anr",
        16 => "updated",
        _ => "other",
    };
    super::diagnostics::android_exit(at as u64, vpn, reason, status);
}
#[unsafe(no_mangle)]
pub extern "C" fn Java_dev_okhsunrog_floppavpn_vpn_ProcessHistory_nativeServiceEvent(
    _env: EnvUnowned<'_>,
    _class: JClass<'_>,
    kind: jint,
) {
    super::diagnostics::service_event(match kind {
        1 => "created",
        2 => "destroyed",
        3 => "revoked",
        4 => "system",
        5 => "stop",
        _ => "unknown",
    })
}
