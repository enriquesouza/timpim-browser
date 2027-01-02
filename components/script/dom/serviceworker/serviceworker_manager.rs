/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The service worker manager persists the descriptor of any registered service workers.
//! It also stores an active workers map, which holds descriptors of running service workers.
//! If an active service worker timeouts, then it removes the descriptor entry from its
//! active_workers map

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{SendError, Sender, select, unbounded};
use fonts::{FontContext, SystemFontServiceProxy};
use net_traits::image_cache::{ImageCache, ImageCacheFactory};
use net_traits::{CoreResourceMsg, CustomResponseMediator};
use paint_api::CrossProcessPaintApi;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericCallback, GenericSender, RoutedReceiver};
use servo_base::id::{PipelineNamespace, ServiceWorkerId, ServiceWorkerRegistrationId};
use servo_config::pref;
use servo_constellation_traits::{
    DOMMessage, Job, JobError, JobResult, JobResultValue, JobType, NavigateWindowClientResult,
    SWManagerSenders, ScopeThings, ServiceWorkerAlgorithm, ServiceWorkerAlgorithmResult,
    ServiceWorkerManagerFactory, ServiceWorkerManagerMsg, ServiceWorkerMsg,
    ServiceWorkerRegistrationInfo, ServiceWorkerScriptSource, ServiceWorkerState,
    StoredWorkerScript, WorkerType,
};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::StorageThreads;
use storage_traits::client_storage::{StorageIdentifier, StorageType};

use crate::dom::abstractworker::{MessageData, WorkerScriptMsg};
use crate::dom::serviceworkerglobalscope::{
    ServiceWorkerControlMsg, ServiceWorkerGlobalScope, ServiceWorkerScriptMsg,
};
use crate::dom::serviceworkerregistration::longest_prefix_match;
use crate::event_loop::svg_font::SvgFontResolver;
use crate::runtime::script_runtime::ThreadSafeJSContext;

enum Message {
    FromResource(CustomResponseMediator),
    FromConstellation(Box<ServiceWorkerMsg>),
}

/// <https://w3c.github.io/ServiceWorker/#dfn-service-worker>
#[derive(Clone)]
pub(crate) struct ServiceWorker {
    /// A unique identifer.
    pub(crate) id: ServiceWorkerId,
    /// <https://w3c.github.io/ServiceWorker/#dfn-script-url>
    pub(crate) script_url: ServoUrl,
    /// The script type used to load this worker.
    pub(crate) worker_type: WorkerType,
    /// A sender to the running service worker scope.
    pub(crate) sender: Sender<ServiceWorkerScriptMsg>,
    /// <https://w3c.github.io/ServiceWorker/#dfn-state>
    pub(crate) state: ServiceWorkerState,
    /// <https://w3c.github.io/ServiceWorker/#service-worker-skip-waiting-flag>
    pub(crate) skip_waiting: bool,
}

impl ServiceWorker {
    fn new(
        script_url: ServoUrl,
        worker_type: WorkerType,
        sender: Sender<ServiceWorkerScriptMsg>,
        id: ServiceWorkerId,
    ) -> ServiceWorker {
        ServiceWorker {
            id,
            script_url,
            worker_type,
            sender,
            state: ServiceWorkerState::Parsed,
            skip_waiting: false,
        }
    }

    /// Forward a DOM message to the running service worker scope.
    fn forward_dom_message(&self, msg: DOMMessage) {
        let DOMMessage {
            origin,
            data,
            pipeline_id,
        } = msg;
        let _ = self.sender.send(ServiceWorkerScriptMsg::CommonWorker(
            WorkerScriptMsg::DOMMessage(MessageData {
                origin,
                pipeline_id,
                data: Box::new(data),
            }),
        ));
    }

    /// Send a message to the running service worker scope.
    fn send_message(
        &self,
        msg: ServiceWorkerScriptMsg,
    ) -> Result<(), SendError<ServiceWorkerScriptMsg>> {
        self.sender.send(msg)
    }
}

/// <https://w3c.github.io/ServiceWorker/#update-registration-state-algorithm>
/// target, a string (one of "installing", "waiting", and "active").
#[derive(Debug)]
enum RegistrationUpdateTarget {
    Installing,
    Waiting,
    Active,
}

/// Shutdown state for one spawned service worker thread. A registration
/// tracks running threads per worker id so finished or redundant threads
/// are promptly terminated and reaped.
struct WorkerThread {
    /// The unique identifier of the worker running on this thread.
    worker_id: ServiceWorkerId,
    /// A channel to send control messages to the worker.
    control_sender: Sender<ServiceWorkerControlMsg>,
    /// A handle to join on the worker thread.
    join_handle: JoinHandle<()>,
    /// A context to request an interrupt.
    context: ThreadSafeJSContext,
    /// The closing flag for the worker.
    closing: Arc<AtomicBool>,
}

impl WorkerThread {
    fn signal_exit(&self) {
        if self
            .control_sender
            .send(ServiceWorkerControlMsg::Exit)
            .is_err()
        {
            warn!("Failed to send exit message to service worker scope.");
        }

        self.closing.store(true, Ordering::SeqCst);
        self.context.request_interrupt_callback();
    }
}

impl Drop for ServiceWorkerRegistration {
    /// <https://html.spec.whatwg.org/multipage/#terminate-a-worker>
    fn drop(&mut self) {
        // Signal every spawned thread to shut down immediately, joining already-finished
        // handles inline and reaping any still-running threads off the manager thread.
        let mut pending_reap = Vec::new();
        for thread in self.worker_threads.drain(..) {
            thread.signal_exit();
            if thread.join_handle.is_finished() {
                if thread.join_handle.join().is_err() {
                    warn!("Failed to join on service worker thread.");
                }
            } else {
                pending_reap.push(thread);
            }
        }
        if pending_reap.is_empty() {
            return;
        }
        if thread::Builder::new()
            .name("SWThreadReaper".to_owned())
            .spawn(move || {
                for thread in pending_reap {
                    if thread.join_handle.join().is_err() {
                        warn!("Failed to join on service worker thread.");
                    }
                }
            })
            .is_err()
        {
            warn!("Failed to spawn service worker reaper thread; detaching worker handles.");
        }
    }
}

/// <https://w3c.github.io/ServiceWorker/#service-worker-registration-concept>
struct ServiceWorkerRegistration {
    /// A unique identifer.
    id: ServiceWorkerRegistrationId,
    /// <https://w3c.github.io/ServiceWorker/#dfn-active-worker>
    active_worker: Option<ServiceWorker>,
    /// <https://w3c.github.io/ServiceWorker/#dfn-waiting-worker>
    waiting_worker: Option<ServiceWorker>,
    /// <https://w3c.github.io/ServiceWorker/#dfn-installing-worker>
    installing_worker: Option<ServiceWorker>,
    /// Shutdown state of every worker thread spawned for this
    /// registration (one per register/update).
    worker_threads: Vec<WorkerThread>,
    /// The last script URL registered for this registration, persisted so
    /// the registration can be restored (and reactivated by an update)
    /// after a restart, before any worker exists again.
    script_url: Option<ServoUrl>,
    /// The script type associated with this registration. It is persisted
    /// so an update after a restart uses the same loader.
    worker_type: WorkerType,
    /// The last fetched script (bytes plus response metadata), persisted
    /// alongside the registration so a restored registration can spawn
    /// its worker without refetching. `None` until a fetch completes;
    /// spawns then fall back to fetching, as before.
    stored_script: Option<StoredWorkerScript>,
}

impl ServiceWorkerRegistration {
    pub(crate) fn new() -> ServiceWorkerRegistration {
        ServiceWorkerRegistration {
            id: ServiceWorkerRegistrationId::new(),
            active_worker: None,
            waiting_worker: None,
            installing_worker: None,
            worker_threads: Vec::new(),
            script_url: None,
            worker_type: WorkerType::Classic,
            stored_script: None,
        }
    }

    fn note_worker_thread(
        &mut self,
        worker_id: ServiceWorkerId,
        join_handle: JoinHandle<()>,
        control_sender: Sender<ServiceWorkerControlMsg>,
        context: ThreadSafeJSContext,
        closing: Arc<AtomicBool>,
    ) {
        self.prune_finished_worker_threads();
        self.worker_threads.push(WorkerThread {
            worker_id,
            control_sender,
            join_handle,
            context,
            closing,
        });
    }

    fn prune_finished_worker_threads(&mut self) {
        let mut idx = 0;
        while idx < self.worker_threads.len() {
            if self.worker_threads[idx].join_handle.is_finished() {
                let thread = self.worker_threads.swap_remove(idx);
                if thread.join_handle.join().is_err() {
                    warn!("Failed to join on finished service worker thread.");
                }
            } else {
                idx += 1;
            }
        }
    }

    fn has_worker_id(&self, worker_id: ServiceWorkerId) -> bool {
        [
            self.installing_worker.as_ref(),
            self.waiting_worker.as_ref(),
            self.active_worker.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|worker| worker.id == worker_id)
    }

    fn terminate_worker_thread(&mut self, worker_id: ServiceWorkerId) {
        self.prune_finished_worker_threads();
        let Some(idx) = self
            .worker_threads
            .iter()
            .position(|thread| thread.worker_id == worker_id)
        else {
            return;
        };
        let thread = self.worker_threads.swap_remove(idx);
        thread.signal_exit();
        if thread.join_handle.is_finished() {
            if thread.join_handle.join().is_err() {
                warn!("Failed to join on finished service worker thread.");
            }
            return;
        }
        if thread::Builder::new()
            .name("SWThreadReaper".to_owned())
            .spawn(move || {
                if thread.join_handle.join().is_err() {
                    warn!("Failed to join on service worker thread.");
                }
            })
            .is_err()
        {
            warn!("Failed to spawn service worker reaper thread; detaching worker handle.");
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#get-newest-worker>
    fn get_newest_worker(&self) -> Option<ServiceWorker> {
        if let Some(worker) = self.installing_worker.as_ref() {
            return Some(worker.clone());
        }
        if let Some(worker) = self.waiting_worker.as_ref() {
            return Some(worker.clone());
        }
        if let Some(worker) = self.active_worker.as_ref() {
            return Some(worker.clone());
        }
        None
    }

    /// Return the script URL and loader from the same newest worker, or from
    /// the persisted registration when no worker exists yet.
    fn get_newest_worker_script_ref(&self) -> Option<(&ServoUrl, WorkerType)> {
        if let Some(worker) = self.installing_worker.as_ref() {
            return Some((&worker.script_url, worker.worker_type));
        }
        if let Some(worker) = self.waiting_worker.as_ref() {
            return Some((&worker.script_url, worker.worker_type));
        }
        if let Some(worker) = self.active_worker.as_ref() {
            return Some((&worker.script_url, worker.worker_type));
        }
        self.script_url
            .as_ref()
            .map(|script_url| (script_url, self.worker_type))
    }

    /// <https://w3c.github.io/ServiceWorker/#update-registration-state>
    fn update_registration_state(
        &mut self,
        target: RegistrationUpdateTarget,
        worker: Option<ServiceWorker>,
    ) {
        let displaced_id = match target {
            RegistrationUpdateTarget::Active => {
                let prev = self.active_worker.take().map(|prev| prev.id);
                self.active_worker = worker;
                prev
            },
            RegistrationUpdateTarget::Waiting => {
                let prev = self.waiting_worker.take().map(|prev| prev.id);
                self.waiting_worker = worker;
                prev
            },
            RegistrationUpdateTarget::Installing => {
                let prev = self.installing_worker.take().map(|prev| prev.id);
                self.installing_worker = worker;
                prev
            },
        };

        if let Some(old_id) = displaced_id &&
            !self.has_worker_id(old_id)
        {
            self.terminate_worker_thread(old_id);
        }

        // TODO: queue registration update tasks.
    }

    /// <https://w3c.github.io/ServiceWorker/#activate>
    fn activate(&mut self, constellation_sender: GenericSender<ServiceWorkerManagerMsg>) {
        // Step 1: If registration’s waiting worker is null, abort these steps.
        if self.waiting_worker.is_none() {
            return;
        }

        // Step 2: If registration’s active worker is not null, then:
        let mut retired_active_id = None;
        if let Some(active_worker) = self.active_worker.as_mut() {
            retired_active_id = Some(active_worker.id);
            // Step 2.2: Run the Update Worker State algorithm passing registration’s active worker and "redundant" as the arguments.
            update_worker_state(
                active_worker,
                ServiceWorkerState::Redundant,
                constellation_sender.clone(),
            );
        }
        // Step 2.1: Terminate registration’s active worker.
        if let Some(retired_id) = retired_active_id {
            self.terminate_worker_thread(retired_id);
        }

        // Step 3: Run the Update Registration State algorithm passing registration,
        // "active"
        // and registration’s waiting worker as the arguments.
        let waiting_worker = self.waiting_worker.take();
        self.update_registration_state(RegistrationUpdateTarget::Active, waiting_worker);

        // Step 4: Run the Update Registration State algorithm passing registration,
        // "waiting"
        // and null as the arguments.
        self.update_registration_state(RegistrationUpdateTarget::Waiting, None);

        // Step 5: Run the Update Worker State algorithm
        // passing registration’s active worker
        // and "activating" as the arguments.
        if let Some(active_worker) = self.active_worker.as_mut() {
            update_worker_state(
                active_worker,
                ServiceWorkerState::Activating,
                constellation_sender.clone(),
            );
        }

        // Step 6: Let matchedClients be a list of service worker clients
        // whose creation URL matches registration’s storage key
        // and registration’s scope url.
        // TODO.

        // Step 7: For each client of matchedClients,
        // queue a task on client’s responsible event loop,
        // using the DOM manipulation task source,
        // to run the following substeps:
        // TODO.

        // Step 8: For each service worker client client who is using registration:
        // TODO.

        // Step 9: Let activeWorker be registration’s active worker.
        // TODO.

        // Step 10: If the result of running the Should Skip Event algorithm with activeWorker
        // and "activate" is false, then:
        // TODO.
        // Step 10.1. If the result of running the Run Service Worker algorithm
        // with activeWorker is not failure, then:
        // TODO.: Currently done in `handle_update_job` but should be done here as well.
        // It is roughly implemented in `update_serviceworker` but not fully spec-conforming
        // Step 10.1.1. Queue a task task on activeWorker’s event loop using
        // the DOM manipulation task source to run the following steps:
        if let Some(ref active_worker) = self.active_worker &&
            active_worker
                .send_message(ServiceWorkerScriptMsg::ActivateEvent)
                .is_err()
        {
            warn!("Failed to send activate event to service worker");
        }
        // Step 10.1.2. Wait for task to have executed or been discarded.
        // TODO
        // Step 10.1.3. Wait for the step labeled WaitForAsynchronousExtensions to complete.
        // TODO

        // Step 11: Run the Update Worker State algorithm passing registration’s active worker
        // and "activated" as the arguments.
        if let Some(active_worker) = self.active_worker.as_mut() {
            update_worker_state(
                active_worker,
                ServiceWorkerState::Activated,
                constellation_sender,
            );
        }
    }
}

/// A structure managing all registrations and workers for a given origin.
/// File holding an origin's persisted registrations inside the
/// `serviceworkerregistration` database directory owned by the client
/// storage registry.
const REGISTRATIONS_FILE: &str = "registrations.postcard";
const REGISTRATIONS_VERSION: u32 = 2;
const LEGACY_REGISTRATIONS_VERSION: u32 = 1;

#[derive(Deserialize)]
struct StoredRegistrationRecord {
    scope_url: String,
    script_url: String,
    #[serde(default)]
    worker_type: WorkerType,
}

#[derive(Deserialize)]
struct StoredRegistrations {
    version: u32,
    registrations: Vec<StoredRegistrationRecord>,
}

#[derive(Serialize)]
struct StoredRegistrationRecordRef<'a> {
    scope_url: &'a str,
    script_url: &'a str,
    worker_type: WorkerType,
}

#[derive(Serialize)]
struct StoredRegistrationsRef<'a> {
    version: u32,
    registrations: Vec<StoredRegistrationRecordRef<'a>>,
}

#[derive(Deserialize)]
struct LegacyStoredRegistrations {
    version: u32,
    registrations: Vec<(String, String)>,
}

/// Load persisted registrations, including their script type. Version 1
/// snapshots predate worker types and are restored as classic workers.
fn load_registrations(dir: &Path) -> Vec<(ServoUrl, ServoUrl, WorkerType)> {
    let path = dir.join(REGISTRATIONS_FILE);
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };

    if let Ok(stored) = postcard::from_bytes::<StoredRegistrations>(&bytes) &&
        stored.version == REGISTRATIONS_VERSION
    {
        return stored
            .registrations
            .into_iter()
            .filter_map(|record| {
                Some((
                    ServoUrl::parse(&record.scope_url).ok()?,
                    ServoUrl::parse(&record.script_url).ok()?,
                    record.worker_type,
                ))
            })
            .collect();
    }

    match postcard::from_bytes::<LegacyStoredRegistrations>(&bytes) {
        Ok(stored) if stored.version == LEGACY_REGISTRATIONS_VERSION => stored
            .registrations
            .into_iter()
            .filter_map(|(scope, script)| {
                Some((
                    ServoUrl::parse(&scope).ok()?,
                    ServoUrl::parse(&script).ok()?,
                    WorkerType::Classic,
                ))
            })
            .collect(),
        Ok(_) => {
            warn!("Ignoring service worker registrations with unknown version: {path:?}");
            Vec::new()
        },
        Err(error) => {
            warn!("Ignoring unreadable service worker registrations {path:?}: {error}");
            Vec::new()
        },
    }
}

/// Persist registrations atomically (temp file, then rename).
fn save_registrations(
    dir: &Path,
    registrations: Vec<StoredRegistrationRecordRef<'_>>,
) -> Result<(), String> {
    let stored = StoredRegistrationsRef {
        version: REGISTRATIONS_VERSION,
        registrations,
    };
    let bytes = postcard::to_stdvec(&stored).map_err(|error| error.to_string())?;
    let temp_path = dir.join(".registrations.postcard.tmp");
    fs::write(&temp_path, bytes).map_err(|error| error.to_string())?;
    fs::rename(&temp_path, dir.join(REGISTRATIONS_FILE)).map_err(|error| error.to_string())
}

/// Sibling of [`REGISTRATIONS_FILE`] holding the fetched script bytes and
/// response metadata per (scope, script URL), in the same registry-owned
/// directory, so restored registrations can spawn without refetching.
const SCRIPTS_FILE: &str = "scripts.postcard";
const SCRIPTS_VERSION: u32 = 1;

#[derive(Deserialize)]
struct StoredScriptRecord {
    scope_url: String,
    script_url: String,
    final_url: String,
    bytes: Vec<u8>,
    headers: Vec<(String, String)>,
    status_code: Option<u16>,
    content_type: Option<String>,
}

#[derive(Deserialize)]
struct StoredScripts {
    version: u32,
    scripts: Vec<StoredScriptRecord>,
}

#[derive(Serialize)]
struct StoredScriptRecordRef<'a> {
    scope_url: &'a str,
    script_url: &'a str,
    final_url: &'a str,
    bytes: &'a [u8],
    headers: &'a [(String, String)],
    status_code: Option<u16>,
    content_type: Option<&'a str>,
}

#[derive(Serialize)]
struct StoredScriptsRef<'a> {
    version: u32,
    scripts: Vec<StoredScriptRecordRef<'a>>,
}

/// Load persisted (scope, script) pairs, if a readable snapshot exists.
/// A missing, corrupt or unknown-version file yields an empty list and
/// spawns fall back to fetching, exactly like [`load_registrations`].
fn load_scripts(dir: &Path) -> Vec<(ServoUrl, StoredWorkerScript)> {
    let path = dir.join(SCRIPTS_FILE);
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    match postcard::from_bytes::<StoredScripts>(&bytes) {
        Ok(stored) if stored.version == SCRIPTS_VERSION => stored
            .scripts
            .into_iter()
            .filter_map(|record| {
                let scope = ServoUrl::parse(&record.scope_url).ok()?;
                let script_url = ServoUrl::parse(&record.script_url).ok()?;
                let final_url = ServoUrl::parse(&record.final_url).ok()?;
                Some((
                    scope,
                    StoredWorkerScript {
                        script_url,
                        final_url,
                        bytes: record.bytes,
                        headers: record.headers,
                        status_code: record.status_code,
                        content_type: record.content_type,
                    },
                ))
            })
            .collect(),
        Ok(_) => {
            warn!("Ignoring service worker scripts with unknown version: {path:?}");
            Vec::new()
        },
        Err(error) => {
            warn!("Ignoring unreadable service worker scripts {path:?}: {error}");
            Vec::new()
        },
    }
}

/// Persist stored scripts atomically (temp file, then rename).
fn save_scripts(dir: &Path, scripts: Vec<StoredScriptRecordRef<'_>>) -> Result<(), String> {
    let stored = StoredScriptsRef {
        version: SCRIPTS_VERSION,
        scripts,
    };
    let bytes = postcard::to_stdvec(&stored).map_err(|error| error.to_string())?;
    let temp_path = dir.join(".scripts.postcard.tmp");
    fs::write(&temp_path, bytes).map_err(|error| error.to_string())?;
    fs::rename(&temp_path, dir.join(SCRIPTS_FILE)).map_err(|error| error.to_string())
}

pub struct ServiceWorkerManager {
    /// <https://w3c.github.io/ServiceWorker/#dfn-scope-to-registration-map>
    registrations: FxHashMap<ServoUrl, ServiceWorkerRegistration>,
    /// Module service workers currently awaiting asynchronous module graph
    /// fetch/link/evaluation before installation begins.
    pending_module_installs: FxHashMap<ServiceWorkerId, (Job, ServiceWorker)>,
    /// Directory holding this origin's persisted registrations, once the
    /// client storage registry has provided it.
    registrations_dir: Option<PathBuf>,
    // own sender to send messages here
    own_sender: GenericSender<ServiceWorkerMsg>,
    /// Sender of messages to the constellation.
    constellation_sender: GenericSender<ServiceWorkerManagerMsg>,
    // receiver to receive messages from constellation
    own_port: RoutedReceiver<ServiceWorkerMsg>,
    // to receive resource messages
    resource_receiver: RoutedReceiver<CustomResponseMediator>,
    /// A shared [`FontContext`] to use for all service workers spawned by this [`ServiceWorkerManager`].
    font_context: Arc<FontContext>,
    /// Image factory used to provide each service worker with their own image cache.
    image_cache_factory: Arc<dyn ImageCacheFactory>,
    /// A shared [`CrossProcessPaintApi`] to use for all service workers spawned by this [`ServiceWorkerManager`].
    paint_api: CrossProcessPaintApi,
}

impl ServiceWorkerManager {
    fn new(
        own_sender: GenericSender<ServiceWorkerMsg>,
        constellation_sender: GenericSender<ServiceWorkerManagerMsg>,
        from_constellation_receiver: RoutedReceiver<ServiceWorkerMsg>,
        resource_port: RoutedReceiver<CustomResponseMediator>,
        font_context: Arc<FontContext>,
        paint_api: CrossProcessPaintApi,
        image_cache_factory: Arc<dyn ImageCacheFactory>,
    ) -> ServiceWorkerManager {
        // Install a pipeline-namespace in the current thread.
        PipelineNamespace::auto_install();

        ServiceWorkerManager {
            registrations: FxHashMap::default(),
            pending_module_installs: FxHashMap::default(),
            registrations_dir: None,
            own_sender,
            constellation_sender,
            own_port: from_constellation_receiver,
            resource_receiver: resource_port,
            font_context,
            paint_api,
            image_cache_factory,
        }
    }

    /// Restore registrations persisted in a previous session for this
    /// manager's origin. Restored registrations have no workers yet; the
    /// next update job (e.g. from `register()`) spawns and installs one.
    fn restore_registrations(
        &mut self,
        origin: &ImmutableOrigin,
        storage_threads: &StorageThreads,
    ) {
        let handle = storage_threads.client_storage_handle();
        let Ok(Ok(proxy_map)) = handle
            .obtain_a_storage_bottle_map(
                StorageType::Local,
                None,
                StorageIdentifier::ServiceWorkerRegistrations,
                origin.clone(),
            )
            .recv()
        else {
            warn!("Failed to obtain service worker registrations storage for {origin:?}");
            return;
        };
        let Ok(Ok((dir, _created))) = proxy_map
            .handle
            .create_database(proxy_map.bottle_id, "registrations".to_owned())
            .recv()
        else {
            warn!("Failed to create service worker registrations database for {origin:?}");
            return;
        };
        let mut stored_scripts: FxHashMap<(ServoUrl, ServoUrl), StoredWorkerScript> =
            load_scripts(&dir)
                .into_iter()
                .map(|(scope, script)| ((scope, script.script_url.clone()), script))
                .collect();
        for (scope, script_url, worker_type) in load_registrations(&dir) {
            if scope.origin() != *origin {
                continue;
            }
            // Attach the persisted script copy for this exact (scope,
            // script URL) pair, if one was stored; without it the next
            // spawn fetches as before.
            let stored_script = stored_scripts.remove(&(scope.clone(), script_url.clone()));
            self.registrations.entry(scope).or_insert_with(|| {
                let mut registration = ServiceWorkerRegistration::new();
                registration.script_url = Some(script_url);
                registration.worker_type = worker_type;
                registration.stored_script = stored_script;
                registration
            });
        }
        self.registrations_dir = Some(dir);
    }

    /// Persist the current registrations of this origin, if a storage
    /// directory is available.
    fn persist_registrations(&self) {
        let Some(dir) = self.registrations_dir.as_deref() else {
            return;
        };
        let registrations: Vec<StoredRegistrationRecordRef<'_>> = self
            .registrations
            .iter()
            .filter_map(|(scope, registration)| {
                let (script_url, worker_type) = registration.get_newest_worker_script_ref()?;
                Some(StoredRegistrationRecordRef {
                    scope_url: scope.as_str(),
                    script_url: script_url.as_str(),
                    worker_type,
                })
            })
            .collect();
        if let Err(error) = save_registrations(dir, registrations) {
            warn!("Failed to persist service worker registrations in {dir:?}: {error}");
        }
        // Persist the fetched script copies in the same directory, keyed
        // by the same (scope, script URL) pairs. Registrations removed
        // from the map (e.g. by `unregister`) drop their stored script
        // here automatically.
        let scripts: Vec<StoredScriptRecordRef<'_>> = self
            .registrations
            .iter()
            .filter_map(|(scope, registration)| {
                let stored = registration.stored_script.as_ref()?;
                Some(StoredScriptRecordRef {
                    scope_url: scope.as_str(),
                    script_url: stored.script_url.as_str(),
                    final_url: stored.final_url.as_str(),
                    bytes: &stored.bytes,
                    headers: &stored.headers,
                    status_code: stored.status_code,
                    content_type: stored.content_type.as_deref(),
                })
            })
            .collect();
        if let Err(error) = save_scripts(dir, scripts) {
            warn!("Failed to persist service worker scripts in {dir:?}: {error}");
        }
    }

    fn get_matching_registration_mut(
        &mut self,
        load_url: &ServoUrl,
    ) -> Option<&mut ServiceWorkerRegistration> {
        let mut best: Option<(usize, &mut ServiceWorkerRegistration)> = None;
        for (scope, registration) in &mut self.registrations {
            if longest_prefix_match(scope, load_url) {
                let scope_len = scope.as_str().len();
                if best
                    .as_ref()
                    .is_none_or(|(best_len, _)| scope_len > *best_len)
                {
                    best = Some((scope_len, registration));
                }
            }
        }
        best.map(|(_, registration)| registration)
    }

    fn handle_message(&mut self) {
        while let Ok(message) = self.receive_message() {
            let should_continue = match message {
                Message::FromConstellation(msg) => self.handle_message_from_constellation(*msg),
                Message::FromResource(msg) => self.handle_message_from_resource(msg),
            };
            if !should_continue {
                for (_, (job, _)) in self.pending_module_installs.drain() {
                    let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                        JobResult::RejectPromise(JobError::TypeError),
                    ));
                }
                for registration in self.registrations.drain() {
                    // Signal shut-down and reap worker threads asynchronously.
                    drop(registration);
                }
                break;
            }
        }
    }

    fn handle_message_from_resource(&mut self, mediator: CustomResponseMediator) -> bool {
        if serviceworker_enabled() &&
            let Some(registration) = self.get_matching_registration_mut(&mediator.load_url) &&
            let Some(ref worker) = registration.active_worker
        {
            // Keep a callback clone so a disconnected worker cannot leave
            // the network request waiting for a response.
            let response_chan = mediator.response_chan.clone();
            if worker
                .send_message(ServiceWorkerScriptMsg::Response(mediator))
                .is_err()
            {
                warn!("Failed to forward response to service worker");
                let _ = response_chan.send(None);
                registration.prune_finished_worker_threads();
            }
            return true;
        }
        let _ = mediator.response_chan.send(None);
        true
    }

    fn receive_message(&mut self) -> generic_channel::ReceiveResult<Message> {
        select! {
            recv(self.own_port) -> result_msg => generic_channel::to_receive_result::<ServiceWorkerMsg>(result_msg).map(|msg| Message::FromConstellation(Box::new(msg))),
            recv(self.resource_receiver) -> result_msg => generic_channel::to_receive_result::<CustomResponseMediator>(result_msg).map(Message::FromResource),
        }
    }

    fn handle_message_from_constellation(&mut self, msg: ServiceWorkerMsg) -> bool {
        match msg {
            ServiceWorkerMsg::Timeout(scope) => {
                if let Some(registration) = self.registrations.get_mut(&scope) {
                    registration.prune_finished_worker_threads();
                    let active_id = registration.active_worker.as_ref().map(|worker| worker.id);
                    let has_newer_worker = registration.waiting_worker.is_some() ||
                        registration
                            .installing_worker
                            .as_ref()
                            .is_some_and(|worker| Some(worker.id) != active_id);
                    if !has_newer_worker && let Some(worker_id) = active_id {
                        registration.terminate_worker_thread(worker_id);
                    }
                }
            },
            ServiceWorkerMsg::ServiceWorkerUpdateFound(registration_id) => {
                for registration in self.registrations.values() {
                    for thread in &registration.worker_threads {
                        if thread
                            .control_sender
                            .send(ServiceWorkerControlMsg::ServiceWorkerUpdateFound(
                                registration_id,
                            ))
                            .is_err()
                        {
                            warn!(
                                "Failed to forward service worker update found from script to worker."
                            );
                        }
                    }
                }
            },
            ServiceWorkerMsg::ForwardDOMMessage(msg, scope_url, worker_id) => {
                if let Some(registration) = self.registrations.get(&scope_url) {
                    let worker = [
                        registration.installing_worker.as_ref(),
                        registration.waiting_worker.as_ref(),
                        registration.active_worker.as_ref(),
                    ]
                    .into_iter()
                    .flatten()
                    .find(|worker| worker.id == worker_id);
                    if let Some(worker) = worker {
                        worker.forward_dom_message(msg);
                    }
                }
            },
            ServiceWorkerMsg::FinishInstall(worker_id) => {
                // Find the relevant worker in the registration map.
                let mut url = None;
                for (scope_url, registration) in self.registrations.iter() {
                    if let Some(worker) = &registration.installing_worker &&
                        worker.id == worker_id
                    {
                        url = Some(scope_url.clone());
                        break;
                    }
                }
                if let Some(url) = url {
                    // <https://w3c.github.io/ServiceWorker/#install>
                    // Now that the waiting condition of step 21 has been met,
                    // we can continue.
                    // Step 22: Invoke Try Activate with registration.
                    self.try_activate_registration(url);
                }
            },
            ServiceWorkerMsg::SkipWaiting(worker_id) => {
                // <https://w3c.github.io/ServiceWorker/#skip-waiting>: set the
                // worker's skip waiting flag and try to activate it.
                let mut scope_url = None;
                for (url, registration) in self.registrations.iter_mut() {
                    for worker in [
                        registration.installing_worker.as_mut(),
                        registration.waiting_worker.as_mut(),
                    ] {
                        if let Some(worker) = worker &&
                            worker.id == worker_id
                        {
                            worker.skip_waiting = true;
                            scope_url = Some(url.clone());
                        }
                    }
                }
                if let Some(scope_url) = scope_url {
                    self.try_activate_registration(scope_url);
                }
            },
            ServiceWorkerMsg::ClaimClients(worker_id) => {
                // <https://w3c.github.io/ServiceWorker/#claim-clients>: only the
                // registration's active worker may claim clients.
                let registration_info =
                    self.registrations.iter().find_map(|(scope, registration)| {
                        let active = registration.active_worker.as_ref()?;
                        if active.id != worker_id {
                            return None;
                        }
                        Some(ServiceWorkerRegistrationInfo {
                            scope_url: scope.clone(),
                            script_url: active.script_url.clone(),
                            storage_key: scope.origin(),
                            id: registration.id,
                            installing_worker: registration
                                .installing_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            waiting_worker: registration
                                .waiting_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            active_worker: Some(active.id),
                        })
                    });
                if let Some(registration) = registration_info &&
                    self.constellation_sender
                        .send(ServiceWorkerManagerMsg::ClaimClients { registration })
                        .is_err()
                {
                    error!("Failed to send ClaimClients message to constellation.");
                }
            },
            ServiceWorkerMsg::MatchRegistrationForNewClient {
                pipeline_id,
                client_url,
            } => {
                // A new client is born controlled when it matches a
                // registration with an active worker; no answer otherwise
                // (the client then starts uncontrolled, as before).
                // <https://w3c.github.io/ServiceWorker/#client-active-service-worker>
                if serviceworker_enabled() &&
                    let Some(registration) =
                        self.match_registration_info(client_url.origin(), &client_url) &&
                    registration.active_worker.is_some() &&
                    self.constellation_sender
                        .send(ServiceWorkerManagerMsg::SetControllerForPipeline {
                            pipeline_id,
                            registration,
                        })
                        .is_err()
                {
                    error!("Failed to send SetControllerForPipeline message to constellation.");
                }
            },
            ServiceWorkerMsg::GetClient {
                worker_id,
                id,
                callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#clients-get>: only
                // clients whose storage key matches the requesting worker's
                // registration may be returned. Unlike `ClaimClients`, this
                // algorithm is not gated on the worker being the
                // registration's active worker: an installing or waiting
                // worker resolves against its registration's storage key
                // too. A worker with no registration resolves with `None`
                // (undefined) instead of hanging.
                let storage_key = self.registrations.iter().find_map(|(scope, registration)| {
                    let is_requesting_worker = [
                        &registration.installing_worker,
                        &registration.waiting_worker,
                        &registration.active_worker,
                    ]
                    .iter()
                    .any(|worker| worker.as_ref().is_some_and(|worker| worker.id == worker_id));
                    is_requesting_worker.then(|| scope.origin())
                });
                if let Some(storage_key) = storage_key {
                    if self
                        .constellation_sender
                        .send(ServiceWorkerManagerMsg::GetClient {
                            storage_key,
                            id,
                            callback: callback.clone(),
                        })
                        .is_err()
                    {
                        error!("Failed to send GetClient message to constellation.");
                        if callback.send(None).is_err() {
                            warn!("Failed to send GetClient result to service worker.");
                        }
                    }
                } else if callback.send(None).is_err() {
                    warn!("Failed to send GetClient result to service worker.");
                }
            },
            ServiceWorkerMsg::MatchAllClients {
                worker_id,
                include_uncontrolled,
                client_type,
                callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#get-the-clients>:
                // any worker of the registration (installing, waiting or
                // active) may enumerate its clients, as in `OpenWindow`
                // below; anything else resolves with the empty list
                // instead of hanging.
                let registration_info =
                    self.registrations.iter().find_map(|(scope, registration)| {
                        let requesting = [
                            registration.installing_worker.as_ref(),
                            registration.waiting_worker.as_ref(),
                            registration.active_worker.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        .find(|worker| worker.id == worker_id)?;
                        Some(ServiceWorkerRegistrationInfo {
                            scope_url: scope.clone(),
                            script_url: requesting.script_url.clone(),
                            storage_key: scope.origin(),
                            id: registration.id,
                            installing_worker: registration
                                .installing_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            waiting_worker: registration
                                .waiting_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            active_worker: registration
                                .active_worker
                                .as_ref()
                                .map(|worker| worker.id),
                        })
                    });
                if let Some(registration) = registration_info {
                    if self
                        .constellation_sender
                        .send(ServiceWorkerManagerMsg::MatchAllClients {
                            registration,
                            include_uncontrolled,
                            client_type,
                            callback: callback.clone(),
                        })
                        .is_err()
                    {
                        error!("Failed to send MatchAllClients message to constellation.");
                        if callback.send(Vec::new()).is_err() {
                            warn!("Failed to send MatchAllClients result to service worker.");
                        }
                    }
                } else if callback.send(Vec::new()).is_err() {
                    warn!("Failed to send MatchAllClients result to service worker.");
                }
            },
            ServiceWorkerMsg::OpenWindow {
                worker_id,
                url,
                response_callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#clients-openwindow>:
                // any worker of the registration (installing, waiting or
                // active) may open a window; unlike ClaimClients above,
                // there is no active-worker requirement.
                let registration_info =
                    self.registrations.iter().find_map(|(scope, registration)| {
                        let requesting = [
                            registration.installing_worker.as_ref(),
                            registration.waiting_worker.as_ref(),
                            registration.active_worker.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        .find(|worker| worker.id == worker_id)?;
                        Some(ServiceWorkerRegistrationInfo {
                            scope_url: scope.clone(),
                            script_url: requesting.script_url.clone(),
                            storage_key: scope.origin(),
                            id: registration.id,
                            installing_worker: registration
                                .installing_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            waiting_worker: registration
                                .waiting_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            active_worker: registration
                                .active_worker
                                .as_ref()
                                .map(|worker| worker.id),
                        })
                    });
                let forwarded = registration_info.is_some_and(|registration| {
                    self.constellation_sender
                        .send(ServiceWorkerManagerMsg::OpenWindow {
                            registration,
                            url,
                            response_callback: response_callback.clone(),
                        })
                        .is_ok()
                });
                if !forwarded {
                    // No window will be opened; answer the worker so
                    // its promise can resolve with null.
                    let _ = response_callback.send(None);
                }
            },
            ServiceWorkerMsg::ForwardWorkerMessage {
                data,
                destination_pipeline_id,
                source,
            } => {
                // <https://w3c.github.io/ServiceWorker/#dom-client-postmessage-message-options>
                // The message must be delivered at the destination client's
                // own script thread, not at the container that registered
                // the worker. Find the registration of the sending worker so
                // the destination can resolve the source ServiceWorker
                // object, then let the constellation route it by pipeline.
                let source_registration =
                    self.registrations.iter().find_map(|(scope, registration)| {
                        let worker = [
                            registration.installing_worker.as_ref(),
                            registration.waiting_worker.as_ref(),
                            registration.active_worker.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        .find(|worker| worker.id == source)?;
                        Some((scope.clone(), worker.script_url.clone()))
                    });
                let Some((scope_url, script_url)) = source_registration else {
                    warn!(
                        "No registration found for service worker sending a message to a client."
                    );
                    return true;
                };
                if self
                    .constellation_sender
                    .send(ServiceWorkerManagerMsg::DeliverClientMessage {
                        pipeline_id: destination_pipeline_id,
                        message: data,
                        source,
                        scope_url,
                        script_url,
                    })
                    .is_err()
                {
                    warn!("Failed to forward message from worker to client.");
                }
            },
            ServiceWorkerMsg::HandleAlgorithm(algorithm) => match algorithm {
                ServiceWorkerAlgorithm::StartRegister(job) => {
                    self.handle_register_job(job);
                },
                ServiceWorkerAlgorithm::Unregister(job) => {
                    self.handle_unregister_job(job);
                },
                ServiceWorkerAlgorithm::Update(job) => {
                    self.handle_update_job(job);
                },
                ServiceWorkerAlgorithm::MatchServiceWorkerRegistration {
                    storage_key,
                    client_url,
                    result_handler,
                } => {
                    self.handle_match_registration(storage_key, client_url, result_handler);
                },
                ServiceWorkerAlgorithm::MatchServiceWorkerRegistrationForReady {
                    storage_key,
                    client_url,
                    result_handler,
                } => {
                    self.handle_match_for_ready(storage_key, client_url, result_handler);
                },
                ServiceWorkerAlgorithm::MatchServiceWorkerRegistrations {
                    storage_key,
                    result_handler,
                } => {
                    self.handle_match_registrations(storage_key, result_handler);
                },
            },
            ServiceWorkerMsg::StoreFetchedScript {
                scope_url,
                script,
                worker_type,
            } => {
                // A worker scope fetched its script over the network:
                // keep the bytes and response metadata so the next spawn
                // of a restored registration can skip the fetch. Unknown
                // scopes and mismatched script URLs or loaders are ignored,
                // leaving the fetch-on-spawn fallback untouched.
                let Some(registration) = self.registrations.get_mut(&scope_url) else {
                    warn!("No registration found for scope URL when storing fetched script.");
                    return true;
                };
                let expected = registration.get_newest_worker_script();
                if !expected
                    .as_ref()
                    .is_some_and(|(script_url, expected_worker_type)| {
                        script_url == &script.script_url && *expected_worker_type == worker_type
                    })
                {
                    warn!("Ignoring fetched script for unexpected script URL or worker type.");
                    return true;
                }
                if registration.stored_script.as_ref() == Some(&script) {
                    // Byte-identical refetch: persisting again would
                    // rewrite every origin's scripts for no change.
                    return true;
                }
                registration.stored_script = Some(script);
                self.persist_registrations();
            },
            ServiceWorkerMsg::ModuleEvaluationFinished {
                worker_id,
                succeeded,
            } => {
                let Some((job, new_worker)) = self.pending_module_installs.remove(&worker_id)
                else {
                    return true;
                };
                if succeeded {
                    if let Some(registration) = self.registrations.get_mut(&job.scope_url) {
                        if registration.script_url.as_ref() != Some(&job.script_url) ||
                            registration.worker_type != new_worker.worker_type
                        {
                            registration.stored_script = None;
                        }
                        registration.script_url = Some(job.script_url.clone());
                        registration.worker_type = new_worker.worker_type;
                    } else {
                        let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                            JobResult::RejectPromise(JobError::TypeError),
                        ));
                        return true;
                    }
                    self.install(job, new_worker);
                } else {
                    let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                        JobResult::RejectPromise(JobError::TypeError),
                    ));
                    if let Some(registration) = self.registrations.get_mut(&job.scope_url) {
                        registration.terminate_worker_thread(worker_id);
                    }
                    let remove_empty = self.registrations.get(&job.scope_url).is_some_and(|reg| {
                        reg.get_newest_worker().is_none() && reg.stored_script.is_none()
                    });
                    if remove_empty {
                        self.registrations.remove(&job.scope_url);
                    }
                }
            },
            ServiceWorkerMsg::FocusWindowClient {
                worker_id,
                pipeline_id,
                response_callback,
            } => {
                let storage_key = self.registrations.iter().find_map(|(scope, registration)| {
                    let is_requesting_worker = [
                        &registration.installing_worker,
                        &registration.waiting_worker,
                        &registration.active_worker,
                    ]
                    .iter()
                    .any(|worker| worker.as_ref().is_some_and(|worker| worker.id == worker_id));
                    is_requesting_worker.then(|| scope.origin())
                });
                let forwarded = storage_key.is_some_and(|storage_key| {
                    self.constellation_sender
                        .send(ServiceWorkerManagerMsg::FocusWindowClient {
                            storage_key,
                            pipeline_id,
                            response_callback: response_callback.clone(),
                        })
                        .is_ok()
                });
                if !forwarded {
                    let _ = response_callback.send(None);
                }
            },
            ServiceWorkerMsg::NavigateWindowClient {
                worker_id,
                pipeline_id,
                url,
                response_callback,
            } => {
                // Only the registration's active worker may navigate clients
                // controlled by it.
                let registration_info =
                    self.registrations.iter().find_map(|(scope, registration)| {
                        let active = registration.active_worker.as_ref()?;
                        if active.id != worker_id {
                            return None;
                        }
                        Some(ServiceWorkerRegistrationInfo {
                            scope_url: scope.clone(),
                            script_url: active.script_url.clone(),
                            storage_key: scope.origin(),
                            id: registration.id,
                            installing_worker: registration
                                .installing_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            waiting_worker: registration
                                .waiting_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            active_worker: Some(active.id),
                        })
                    });
                let forwarded = registration_info.is_some_and(|registration| {
                    self.constellation_sender
                        .send(ServiceWorkerManagerMsg::NavigateWindowClient {
                            registration,
                            pipeline_id,
                            url,
                            response_callback: response_callback.clone(),
                        })
                        .is_ok()
                });
                if !forwarded {
                    let _ = response_callback.send(NavigateWindowClientResult::Failed);
                }
            },
            ServiceWorkerMsg::Exit => return false,
            ServiceWorkerMsg::SetNetworkOnlineState(online) => {
                for registration in self.registrations.values() {
                    for worker in [
                        &registration.active_worker,
                        &registration.waiting_worker,
                        &registration.installing_worker,
                    ] {
                        let Some(worker) = worker else { continue };
                        if worker
                            .send_message(ServiceWorkerScriptMsg::SetNetworkOnlineState(online))
                            .is_err()
                        {
                            warn!("Failed to send network online state to service worker.");
                        }
                    }
                }
            },
        }
        true
    }

    /// <https://w3c.github.io/ServiceWorker/#try-activate>
    fn try_activate_registration(&mut self, url: ServoUrl) {
        let mut activated_info = None;
        if let Some(registration) = self.registrations.get_mut(&url) {
            // Step 1: If registration’s waiting worker is null, return.
            if registration.waiting_worker.is_none() {
                return;
            }

            // Step 2: If registration’s active worker is not null and registration’s active worker’s state is "activating", return.
            if let Some(active_worker) = registration.active_worker.as_ref() &&
                active_worker.state == ServiceWorkerState::Activating
            {
                return;
            }

            // Step 3: Invoke Activate with registration if either of the following is true:
            // - registration’s active worker is null.
            // - The result of running Service Worker Has No Pending Events with registration’s active worker is true,
            // and no service worker client is using registration
            // or registration’s waiting worker’s skip waiting flag is set.
            // Note: Has No Pending Events is not implemented yet,
            // for now using the first and third conditions.
            let waiting_skip_waiting = registration
                .waiting_worker
                .as_ref()
                .is_some_and(|worker| worker.skip_waiting);
            if registration.active_worker.is_none() || waiting_skip_waiting {
                registration.activate(self.constellation_sender.clone());
                // Steps 6-7 of Activate: matching clients with a pending
                // ready promise resolve it with this registration. The
                // constellation fans this out to candidate pipelines.
                if let Some(active) = registration.active_worker.as_ref() {
                    activated_info = Some(ServiceWorkerRegistrationInfo {
                        scope_url: url.clone(),
                        script_url: active.script_url.clone(),
                        storage_key: url.origin(),
                        id: registration.id,
                        // The worker that just activated is no longer
                        // installing; never report it in both slots.
                        installing_worker: registration
                            .installing_worker
                            .as_ref()
                            .map(|worker| worker.id)
                            .filter(|id| *id != active.id),
                        waiting_worker: registration
                            .waiting_worker
                            .as_ref()
                            .map(|worker| worker.id),
                        active_worker: Some(active.id),
                    });
                }
            }
        }
        if let Some(registration) = activated_info &&
            self.constellation_sender
                .send(ServiceWorkerManagerMsg::ResolveReady { registration })
                .is_err()
        {
            error!("Failed to send ResolveReady message to constellation.");
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#unregister>
    fn handle_unregister_job(&mut self, job: Job) {
        // Step 1: Let registration be the result of running Get Registration given job’s storage key and job’s scope url.
        let Some(mut registration) = self.registrations.remove(&job.scope_url) else {
            // Step 2: If registration is null, then:
            // Step 2.1: Invoke Resolve Job Promise with job and false.
            if job
                .client
                .send(ServiceWorkerAlgorithmResult::Job(
                    JobResult::ResolvePromise(JobResultValue::Unregister(false)),
                ))
                .is_err()
            {
                warn!("Failed to send unregister result to script.");
            }
            // Step 2.2: Invoke Finish Job with job and abort these steps.
            // TODO: Finish Job.
            return;
        };

        // Cancel any in-flight async module installations for this scope.
        let pending_ids: Vec<ServiceWorkerId> = self
            .pending_module_installs
            .iter()
            .filter_map(|(id, (pending_job, _))| {
                (pending_job.scope_url == job.scope_url).then_some(*id)
            })
            .collect();
        for id in pending_ids {
            if let Some((pending_job, _)) = self.pending_module_installs.remove(&id) {
                let _ = pending_job.client.send(ServiceWorkerAlgorithmResult::Job(
                    JobResult::RejectPromise(JobError::TypeError),
                ));
            }
        }

        // Step 3: Remove registration map[(registration’s storage key, job’s scope url)].
        // Note: done by removing the registration from the map above.
        self.persist_registrations();

        // Step 4: Invoke Resolve Job Promise with job and true.
        if job
            .client
            .send(ServiceWorkerAlgorithmResult::Job(
                JobResult::ResolvePromise(JobResultValue::Unregister(true)),
            ))
            .is_err()
        {
            warn!("Failed to send unregister result to script.");
        }

        // Step 5: Invoke Try Clear Registration with registration. Broadcast
        // redundant once per distinct worker before dropping the descriptors.
        let constellation_sender = self.constellation_sender.clone();
        let mut notified = Vec::new();
        for worker in [
            registration.installing_worker.as_mut(),
            registration.waiting_worker.as_mut(),
            registration.active_worker.as_mut(),
        ] {
            if let Some(worker) = worker &&
                !notified.contains(&worker.id)
            {
                notified.push(worker.id);
                update_worker_state(
                    worker,
                    ServiceWorkerState::Redundant,
                    constellation_sender.clone(),
                );
            }
        }

        // Step 6: Invoke Finish Job with job.
        // TODO: Finish Job.
        // Dropping `registration` here signals shutdown and reaps worker threads
        // asynchronously off the manager thread.
    }

    /// <https://w3c.github.io/ServiceWorker/#match-service-worker-registration>
    fn find_matching_registration(
        &self,
        storage_key: ImmutableOrigin,
        client_url: ServoUrl,
    ) -> Option<ServiceWorkerRegistrationInfo> {
        self.match_registration_info(storage_key, &client_url)
    }

    /// Steps 2-9 of Match Service Worker Registration, shared by
    /// `handle_match_registration` and the born-controlled query for new
    /// clients (`ServiceWorkerMsg::MatchRegistrationForNewClient`).
    fn match_registration_info(
        &self,
        storage_key: ImmutableOrigin,
        client_url: &ServoUrl,
    ) -> Option<ServiceWorkerRegistrationInfo> {
        let client_url_string = client_url.as_str();
        let mut best: Option<(&ServoUrl, &ServiceWorkerRegistration)> = None;

        for (entry_scope, registration) in &self.registrations {
            if storage_key != entry_scope.origin() {
                continue;
            }
            let scope_str = entry_scope.as_str();
            if client_url_string.starts_with(scope_str) &&
                best.is_none_or(|(best_scope, _)| scope_str.len() > best_scope.as_str().len())
            {
                best = Some((entry_scope, registration));
            }
        }

        let (matching_scope, registration) = best?;
        debug_assert_eq!(matching_scope.origin(), client_url.origin());

        // Step 9: Return the result of running Get Registration given storage key and matchingScope.
        // A registration restored from disk has no worker yet; fall back
        // to its persisted script URL.
        let script_url = registration
            .get_newest_worker()
            .map(|worker| worker.script_url)
            .or_else(|| registration.script_url.clone())?;
        Some(ServiceWorkerRegistrationInfo {
            scope_url: matching_scope.clone(),
            script_url,
            storage_key,
            id: registration.id,
            installing_worker: registration
                .installing_worker
                .as_ref()
                .map(|worker| worker.id),
            waiting_worker: registration.waiting_worker.as_ref().map(|worker| worker.id),
            active_worker: registration.active_worker.as_ref().map(|worker| worker.id),
        })
    }

    fn handle_match_registration(
        &self,
        storage_key: ImmutableOrigin,
        client_url: ServoUrl,
        result_handler: GenericCallback<ServiceWorkerAlgorithmResult>,
    ) {
        let info = self.find_matching_registration(storage_key, client_url);
        if result_handler
            .send(ServiceWorkerAlgorithmResult::MatchServiceWorkerRegistration(info))
            .is_err()
        {
            warn!("Failed to send match registration result to script.");
        }
    }

    /// Parallel steps of the `ready` getter; same match as above, reported
    /// on a distinct result variant so the container does not consume a
    /// pending job/match promise.
    fn handle_match_for_ready(
        &self,
        storage_key: ImmutableOrigin,
        client_url: ServoUrl,
        result_handler: GenericCallback<ServiceWorkerAlgorithmResult>,
    ) {
        let info = self.find_matching_registration(storage_key, client_url);
        if result_handler
            .send(ServiceWorkerAlgorithmResult::MatchForReady(info))
            .is_err()
        {
            warn!("Failed to send match-for-ready result to script.");
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#get-registrations>
    fn find_matching_registrations(
        &self,
        storage_key: ImmutableOrigin,
    ) -> Vec<ServiceWorkerRegistrationInfo> {
        // Step 1: Let registrations be an empty list.
        // Step 2: For each (entry storage key, entry scope) of registration map:
        // Step 2.1: If entry storage key equals storage key, then append the
        // result of running Get Registration given entry storage key and
        // entry scope to the end of registrations.
        //
        // Note: a registration restored from disk has no worker yet; fall
        // back to its persisted script URL, as `match_registration_info`
        // does. Registrations without any script URL are skipped.
        let mut infos: Vec<ServiceWorkerRegistrationInfo> = self
            .registrations
            .iter()
            .filter(|(scope, _registration)| scope.origin() == storage_key)
            .filter_map(|(scope, registration)| {
                let script_url = registration
                    .get_newest_worker()
                    .map(|worker| worker.script_url)
                    .or_else(|| registration.script_url.clone())?;
                Some(ServiceWorkerRegistrationInfo {
                    scope_url: scope.clone(),
                    script_url,
                    storage_key: storage_key.clone(),
                    id: registration.id,
                    installing_worker: registration
                        .installing_worker
                        .as_ref()
                        .map(|worker| worker.id),
                    waiting_worker: registration.waiting_worker.as_ref().map(|worker| worker.id),
                    active_worker: registration.active_worker.as_ref().map(|worker| worker.id),
                })
            })
            .collect();

        // Step 3: Return registrations, which is in creation order.
        // Note: the registration map is a `HashMap` without a stable
        // order, but registration ids are assigned sequentially within
        // this manager's pipeline namespace (`ServiceWorkerRegistration::new`),
        // so sorting by id restores creation order.
        infos.sort_by_key(|info| info.id);
        infos
    }

    /// Parallel steps of `getRegistrations()`; same filter as above,
    /// reported on a distinct result variant so the container does not
    /// consume a pending job/match promise.
    fn handle_match_registrations(
        &self,
        storage_key: ImmutableOrigin,
        result_handler: GenericCallback<ServiceWorkerAlgorithmResult>,
    ) {
        let infos = self.find_matching_registrations(storage_key);
        if result_handler
            .send(ServiceWorkerAlgorithmResult::MatchServiceWorkerRegistrations(infos))
            .is_err()
        {
            warn!("Failed to send match registrations result to script.");
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#register-algorithm>
    fn handle_register_job(&mut self, job: Job) {
        // Step 1: If the result of running potentially trustworthy origin with the origin of job’s script url as the argument is Not Trusted, then:
        if !job.script_url.origin().is_potentially_trustworthy() {
            // Step 1.1: Invoke Reject Job Promise with job and "SecurityError" DOMException.
            if job
                .client
                .send(ServiceWorkerAlgorithmResult::Job(JobResult::RejectPromise(
                    JobError::SecurityError,
                )))
                .is_err()
            {
                warn!("Failed to send reject job promise result to script.");
            }

            // TODO Step 1.2: Invoke Finish Job with job and abort these steps.
            // TODO: Finish Job.
            return;
        }

        // Step 2: If job’s script url’s origin and job’s referrer’s origin are not same origin, then:
        // Step 3: If job’s scope url’s origin and job’s referrer’s origin are not same origin, then:
        // Note: both steps done in one conditional.
        if job.script_url.origin() != job.referrer.origin() ||
            job.scope_url.origin() != job.referrer.origin()
        {
            // Step 2.1: Invoke Reject Job Promise with job and "SecurityError" DOMException
            if job
                .client
                .send(ServiceWorkerAlgorithmResult::Job(JobResult::RejectPromise(
                    JobError::SecurityError,
                )))
                .is_err()
            {
                warn!("Failed to send reject job promise result to script.");
            }

            // TODO Step 2.2: Invoke Finish Job with job and abort these steps.
            return;
        }

        let job_worker_type = job
            .scope_things
            .as_ref()
            .map(|scope_things| scope_things.worker_type)
            .unwrap_or_default();

        // Step 4: Let registration be the result of running Get Registration given job’s storage key and job’s scope url.
        if let Some(registration) = self.registrations.get(&job.scope_url) {
            // Step 5: If registration is not null, then:

            // Step 5.1: Let newestWorker be the result of running the Get Newest Worker algorithm passing registration as the argument.
            let newest_worker = registration.get_newest_worker();

            // step 5.2: If newestWorker is not null,
            // job’s script url equals newestWorker’s script url,
            // job’s worker type equals newestWorker’s type,
            // and job’s update via cache mode’s value equals registration’s update via cache mode, then:
            if newest_worker.is_some_and(|worker| {
                worker.script_url == job.script_url && worker.worker_type == job_worker_type
            }) {
                // TODO: Check cache mode.

                // Step 5.2.1: Invoke Resolve Job Promise with job and registration.
                let client = job.client.clone();
                let _ = client.send(ServiceWorkerAlgorithmResult::Job(
                    JobResult::ResolvePromise(JobResultValue::Register(
                        ServiceWorkerRegistrationInfo {
                            scope_url: job.scope_url.clone(),
                            script_url: job.script_url.clone(),
                            storage_key: job.storage_key.clone(),
                            id: registration.id,
                            installing_worker: registration
                                .installing_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            waiting_worker: registration
                                .waiting_worker
                                .as_ref()
                                .map(|worker| worker.id),
                            active_worker: registration
                                .active_worker
                                .as_ref()
                                .map(|worker| worker.id),
                        },
                    )),
                ));

                // Step 5.2.2: Invoke Finish Job with job and abort these steps.
                // TODO: Finish Job.
                return;
            }
        } else {
            // Step 6: Else
            // Step 6.1: Invoke Set Registration algorithm with job’s storage key, job’s scope url, and job’s update via cache mode.
            let mut new_registration = ServiceWorkerRegistration::new();
            new_registration.script_url = Some(job.script_url.clone());
            new_registration.worker_type = job_worker_type;
            self.registrations
                .insert(job.scope_url.clone(), new_registration);
        }

        // Step 7: Invoke Update algorithm passing job as the argument.
        // Keep `job.job_type == JobType::Register` so `handle_update_job`
        // allows changing script URL or worker type without mutating the
        // existing registration before the new worker succeeds.
        self.handle_update_job(job);
    }

    /// <https://www.w3.org/TR/service-workers/#install>
    fn install(&mut self, job: Job, mut new_worker: ServiceWorker) {
        // Step 1. Let installFailed be false.
        let mut install_failed = false;

        // Step 2. Let newestWorker be the result of running
        // Get Newest Worker algorithm passing registration as its argument.
        //
        // We only need to check if it exists later, so store as bool instead
        let newest_worker = self
            .registrations
            .get(&job.scope_url)
            .is_some_and(|registration| registration.get_newest_worker().is_some());

        // Step 3. Set registration’s update via cache mode to job’s update via cache mode.
        // TODO

        // Step 5: Run the Update Worker State algorithm
        // passing registration’s installing worker and "installing" as the arguments.
        // Note: running now so that the worker passed to the registration below is in the right state.
        // TODO: review how workers are passed around and mutated in this module.
        update_worker_state(
            &mut new_worker,
            ServiceWorkerState::Installing,
            self.constellation_sender.clone(),
        );

        let (registration_id, installing_worker_id, waiting_worker_id, active_worker_id) = {
            let Some(registration) = self.registrations.get_mut(&job.scope_url) else {
                error!("Registration should exist when installing a worker.");
                return;
            };

            // Step 4: Run the Update Registration State algorithm passing registration, "installing" and worker as the arguments.
            registration.update_registration_state(
                RegistrationUpdateTarget::Installing,
                Some(new_worker.clone()),
            );
            (
                registration.id,
                registration
                    .installing_worker
                    .as_ref()
                    .map(|worker| worker.id),
                registration.waiting_worker.as_ref().map(|worker| worker.id),
                registration.active_worker.as_ref().map(|worker| worker.id),
            )
        };

        // Step 6. Invoke Resolve Job Promise with job and registration
        let client = job.client.clone();
        if client
            .send(ServiceWorkerAlgorithmResult::Job(
                JobResult::ResolvePromise(JobResultValue::Register(
                    ServiceWorkerRegistrationInfo {
                        scope_url: job.scope_url.clone(),
                        storage_key: job.storage_key.clone(),
                        script_url: job.script_url.clone(),
                        id: registration_id,
                        installing_worker: installing_worker_id,
                        waiting_worker: waiting_worker_id,
                        active_worker: active_worker_id,
                    },
                )),
            ))
            .is_err()
        {
            warn!("Failed to send resolve job promise result to script.");
        }

        // Step 7. Let settingsObjects be all environment settings
        // objects whose origin is registration’s scope url’s origin.
        // Step 8. For each settingsObject of settingsObjects,
        // queue a task on settingsObject’s responsible event loop in the
        // DOM manipulation task source to run the following steps:
        if self
            .constellation_sender
            .send(ServiceWorkerManagerMsg::UpdateFound {
                registration_id,
                origin: new_worker.script_url.origin(),
            })
            .is_err()
        {
            error!("Failed to send UpdateFound message to constellation.");
        }

        // The registration now exists with an installing worker: persist it
        // so it can be restored (and reactivated by an update) after a
        // restart.
        self.persist_registrations();

        // Step 9. Let installingWorker be registration’s installing worker.
        //
        // That's set to new_worker instead.

        // Step 10. If the result of running the Should Skip Event algorithm
        // with installingWorker and "install" is false, then:
        // TODO
        // Step 10.1. Let forceBypassCache be true if job’s
        // force bypass cache flag is set, and false otherwise.
        // TODO
        // Step 10.2. If the result of running the Run Service Worker algorithm
        // with installingWorker and forceBypassCache is failure, then:
        // TODO
        // Step 10.3. Else:
        // Step 10.3.1. Queue a task task on installingWorker’s event loop
        // using the DOM manipulation task source to run the following steps:
        // If task is discarded, set installFailed to true.
        if new_worker
            .send_message(ServiceWorkerScriptMsg::InstallEvent)
            .is_err()
        {
            install_failed = true;
        }

        // Step 10.3.2. Wait for task to have executed or been discarded.
        // TODO
        // Step 10.3.3. Wait for the step labeled WaitForAsynchronousExtensions to complete.
        // TODO

        // Step 11. If installFailed is true, then:
        if install_failed {
            // Step 11.1. Run the Update Worker State algorithm passing registration’s
            // installing worker and "redundant" as the arguments.
            update_worker_state(
                &mut new_worker,
                ServiceWorkerState::Redundant,
                self.constellation_sender.clone(),
            );

            // Step 11.2. Run the Update Registration State algorithm passing registration,
            // "installing" and null as the arguments.
            {
                let Some(registration) = self.registrations.get_mut(&job.scope_url) else {
                    error!("Registration should exist when installing a worker.");
                    return;
                };
                registration.update_registration_state(RegistrationUpdateTarget::Installing, None);
                registration.terminate_worker_thread(new_worker.id);
            }

            // Step 11.3. If newestWorker is null, then remove registration
            // map[(registration’s storage key, serialized registration’s scope url)].
            if !newest_worker {
                self.registrations.remove(&job.scope_url);
                self.persist_registrations();
            }

            // Step 11.4. Invoke Finish Job with job and abort these steps.
            return;
        }

        // Step 19: Run the Update Worker State algorithm
        // passing registration’s waiting worker and "installed" as the arguments.
        // Note: running here so the worker passed to the registration below is in the right state.
        update_worker_state(
            &mut new_worker,
            ServiceWorkerState::Installed,
            self.constellation_sender.clone(),
        );

        let Some(registration) = self.registrations.get_mut(&job.scope_url) else {
            error!("Registration should exist when installing a worker.");
            return;
        };

        // Step 17: Run the Update Registration State algorithm passing registration,
        // "waiting" and registration’s installing worker as the arguments.
        registration.update_registration_state(RegistrationUpdateTarget::Waiting, Some(new_worker));

        // Step 18: Run the Update Registration State algorithm passing registration, "installing" and null as the arguments.
        // TODO: registration.update_registration_state(RegistrationUpdateTarget::Installing, None);
        // Note: commenting out for now, because it causes errors in tests,
        // probably because we are still lacking functionality elsewhere.

        // Step 20: Wait for all the tasks queued by Update Worker State invoked in this algorithm to have executed.
        // Note: the algorithm will continue in the handler for the ServiceWorkerMsg::FinishInstall message.

        // Step 21. Invoke Try Activate with registration.
        self.try_activate_registration(job.scope_url);
    }

    /// <https://w3c.github.io/ServiceWorker/#update>
    fn handle_update_job(&mut self, job: Job) {
        // Step 1: Get registration.
        let mut remove_empty_scope = None;
        let result =
            if let Some(registration) = self.registrations.get_mut(&job.scope_url) {
                // Step 3.
                let newest_worker = registration.get_newest_worker();

                // Step 4: Only `registration.update()` jobs reject when
                // `newestWorker`'s script URL differs. Register jobs are
                // allowed to update the script URL or worker type.
                if job.job_type == JobType::Update {
                    if let Some(worker) = newest_worker.as_ref() &&
                        worker.script_url != job.script_url
                    {
                        let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                            JobResult::RejectPromise(JobError::TypeError),
                        ));
                        return;
                    }
                }

                let Some(mut scope_things) = job.scope_things.clone() else {
                    let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                        JobResult::RejectPromise(JobError::TypeError),
                    ));
                    return;
                };

                // Step 5.4: Update jobs use newestWorker's type (or the
                // registration's persisted loader when restored without a live
                // worker). Register jobs keep the requested options.type.
                if job.job_type == JobType::Update {
                    scope_things.worker_type = newest_worker
                        .as_ref()
                        .map(|worker| worker.worker_type)
                        .unwrap_or(registration.worker_type);
                }

                // A restored registration with no live worker yet and a
                // persisted script copy for this exact script URL and loader
                // spawns with that copy as a fallback: the scope still fetches
                // first (so a new script on the server is picked up and
                // refreshes the copy), and only a failed fetch evaluates
                // the stored bytes. Every other case keeps plain `Fetch`,
                // exactly as before.
                if newest_worker.is_none() &&
                    registration.worker_type == scope_things.worker_type &&
                    let Some(stored) = registration.stored_script.clone() &&
                    stored.script_url == job.script_url
                {
                    scope_things.script_source =
                        ServiceWorkerScriptSource::FetchWithStoredFallback(stored);
                }

                let image_cache = self.image_cache_factory.create(
                    scope_things.webview_id,
                    scope_things.init.pipeline_id,
                    &self.paint_api,
                    Arc::new(SvgFontResolver::new(self.font_context.clone())),
                );

                let is_module = scope_things.worker_type == WorkerType::Module;

                // Very roughly steps 5 to 18.
                // TODO: implement all steps precisely.
                if let Some((new_worker, join_handle, control_sender, context, closing)) =
                    update_serviceworker(
                        registration.id,
                        self.own_sender.clone(),
                        job.scope_url.clone(),
                        scope_things,
                        self.font_context.clone(),
                        image_cache,
                    )
                {
                    // Since we've just started the worker thread, ensure we can shut it down later.
                    registration.note_worker_thread(
                        new_worker.id,
                        join_handle,
                        control_sender,
                        context,
                        closing,
                    );

                    if !is_module {
                        if registration.script_url.as_ref() != Some(&job.script_url) ||
                            registration.worker_type != new_worker.worker_type
                        {
                            registration.stored_script = None;
                        }
                        registration.script_url = Some(job.script_url.clone());
                        registration.worker_type = new_worker.worker_type;
                    }

                    Some((job, new_worker, is_module))
                } else {
                    let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                        JobResult::RejectPromise(JobError::TypeError),
                    ));
                    if registration.get_newest_worker().is_none() &&
                        registration.stored_script.is_none()
                    {
                        remove_empty_scope = Some(job.scope_url.clone());
                    }
                    None
                }
            } else {
                // Step 2
                let _ =
                    job.client
                        .send(ServiceWorkerAlgorithmResult::Job(JobResult::RejectPromise(
                            JobError::TypeError,
                        )));
                None
            };

        if let Some(scope_url) = remove_empty_scope {
            self.registrations.remove(&scope_url);
        }

        let Some((job, new_worker, is_module)) = result else {
            return;
        };

        if is_module {
            // Defer installation until the worker reports that asynchronous
            // module graph fetch, linking, and evaluation (including top-level
            // await) succeeded.
            self.pending_module_installs
                .insert(new_worker.id, (job, new_worker));
            return;
        }

        // Step 17: Else, invoke Install algorithm with job, worker, and registration as its arguments.
        self.install(job, new_worker);
    }
}

/// <https://w3c.github.io/ServiceWorker/#update-worker-state>
fn update_worker_state(
    worker: &mut ServiceWorker,
    state: ServiceWorkerState,
    constellation_sender: GenericSender<ServiceWorkerManagerMsg>,
) {
    // Step 1: Assert: state is not "parsed".
    debug_assert!(!matches!(state, ServiceWorkerState::Parsed));

    // Step 2: Set worker’s state to state.
    worker.state = state.clone();

    // Step 3: Let settingsObjects be all environment settings objects whose origin is worker’s script url’s origin.
    // Step 4: For each settingsObject of settingsObjects, queue a task on settingsObject’s responsible event loop.
    // Note: task will be queued to all pipelines for the script origin by the constellation.
    let origin = worker.script_url.origin();
    if constellation_sender
        .send(ServiceWorkerManagerMsg::UpdateWorkerState {
            worker_id: worker.id,
            state,
            origin,
        })
        .is_err()
    {
        error!("Failed to send UpdateWorkerState message to constellation.");
    }
}

/// <https://w3c.github.io/ServiceWorker/#update-algorithm>
fn update_serviceworker(
    registration_id: ServiceWorkerRegistrationId,
    own_sender: GenericSender<ServiceWorkerMsg>,
    scope_url: ServoUrl,
    mut scope_things: ScopeThings,
    font_context: Arc<FontContext>,
    image_cache: Arc<dyn ImageCache>,
) -> Option<(
    ServiceWorker,
    JoinHandle<()>,
    Sender<ServiceWorkerControlMsg>,
    ThreadSafeJSContext,
    Arc<AtomicBool>,
)> {
    let (sender, receiver) = unbounded();
    #[cfg(feature = "devtools")]
    let devtools_receiver = {
        use devtools_traits::{DevtoolsPageInfo, ScriptToDevtoolsControlMsg};

        if let Some((devtools_sender, devtools_receiver)) = generic_channel::channel() {
            scope_things.init.from_devtools_sender = Some(devtools_sender);

            if let Some(ref chan) = scope_things.devtools_chan &&
                let Some(ref sender) = scope_things.init.from_devtools_sender
            {
                let page_info = DevtoolsPageInfo {
                    title: format!("Service Worker for {}", scope_things.script_url),
                    url: scope_things.script_url.clone(),
                    is_top_level_global: false,
                    is_service_worker: true,
                };
                let _ = chan.send(ScriptToDevtoolsControlMsg::NewGlobal(
                    (
                        scope_things.browsing_context_id,
                        scope_things.init.pipeline_id,
                        Some(scope_things.worker_id),
                        scope_things.webview_id,
                    ),
                    sender.clone(),
                    page_info,
                ));
            }

            Some(devtools_receiver)
        } else {
            warn!("Failed to create devtools channel for service worker.");
            None
        }
    };

    #[cfg(not(feature = "devtools"))]
    let devtools_receiver = None;

    let worker_id = ServiceWorkerId::new();

    let (control_sender, control_receiver) = unbounded();
    let (context_sender, context_receiver) = unbounded();
    let closing = Arc::new(AtomicBool::new(false));

    let worker_type = scope_things.worker_type;
    let Ok(join_handle) = ServiceWorkerGlobalScope::run_serviceworker_scope(
        registration_id,
        scope_things.clone(),
        sender.clone(),
        receiver,
        devtools_receiver,
        own_sender,
        scope_url,
        control_receiver,
        context_sender,
        closing.clone(),
        font_context,
        image_cache,
        worker_id,
    ) else {
        warn!(
            "Failed to spawn service worker thread for {}",
            scope_things.script_url
        );
        return None;
    };

    let Ok(context) = context_receiver.recv() else {
        warn!(
            "Service worker thread exited before sending JS context for {}",
            scope_things.script_url
        );
        let _ = join_handle.join();
        return None;
    };

    Some((
        ServiceWorker::new(scope_things.script_url, worker_type, sender, worker_id),
        join_handle,
        control_sender,
        context,
        closing,
    ))
}

impl ServiceWorkerManagerFactory for ServiceWorkerManager {
    fn create(
        sw_senders: SWManagerSenders,
        origin: ImmutableOrigin,
        image_cache_factory: Arc<dyn ImageCacheFactory>,
    ) {
        let Some((resource_chan, resource_port)) = generic_channel::channel() else {
            warn!("Failed to create resource channel for ServiceWorkerManager.");
            return;
        };

        let SWManagerSenders {
            constellation_sender,
            resource_threads,
            own_sender,
            receiver,
            system_font_service_sender,
            paint_api,
            storage_threads,
        } = sw_senders;

        let from_constellation = receiver.route_preserving_errors();
        let resource_port = resource_port.route_preserving_errors();
        let _ = resource_threads
            .core_thread
            .send(CoreResourceMsg::NetworkMediator(
                resource_chan,
                origin.clone(),
            ));

        let font_context = Arc::new(FontContext::new(
            SystemFontServiceProxy::new(&system_font_service_sender),
            paint_api.clone(),
            resource_threads,
        ));

        let swmanager_thread = move || {
            let mut manager = ServiceWorkerManager::new(
                own_sender,
                constellation_sender,
                from_constellation,
                resource_port,
                font_context,
                paint_api,
                image_cache_factory,
            );
            manager.restore_registrations(&origin, &storage_threads);
            manager.handle_message();
        };
        if thread::Builder::new()
            .name("SvcWorkerManager".to_owned())
            .spawn(swmanager_thread)
            .is_err()
        {
            warn!("ServiceWorkerManager thread spawning failed");
        }
    }
}

pub(crate) fn serviceworker_enabled() -> bool {
    pref!(dom_serviceworker_enabled)
}
