/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Built-in pure-Rust Ad & Tracker Blocker for Servo's networking stack.
//!
//! Designed for zero-regex O(host label count) subresource filtering with strict
//! safety invariants:
//! - Never blocks top-level document navigations (`Destination::Document`).
//! - Never blocks first-party host matches.
//! - Never blocks `localhost`, `127.0.0.1`, `::1`, or non-network schemes
//!   (`about:`, `data:`, `blob:`, `file:`).
//! - Supports per-site allowlisting, ABP/hosts/cosmetic user rules from
//!   `<config_dir>/adblock-rules.txt`, live block counters, and a compact
//!   pure-CSS cosmetic stylesheet for hiding standard ad containers.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use log::{debug, warn};
use net_traits::request::{Destination, Origin, Request};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_config::prefs::PRODUCT_NAME;
use servo_url::{Host, ImmutableOrigin};
use url::Url;

/// File name of optional user-supplied filter rules inside `<config_dir>`.
pub const USER_RULES_FILENAME: &str = "adblock-rules.txt";

/// Cap distinct page hosts tracked in `blocked_by_host` to prevent unbounded
/// memory growth in long-lived browser sessions.
const MAX_TRACKED_HOSTS: usize = 8192;

/// High-signal ad networks, trackers, beacons, and telemetry domains.
///
/// Curated to avoid breaking logins/OAuth, major CDNs, YouTube video playback,
/// Google Fonts, Stripe/payment providers, or `alugue.io`.
const BUILTIN_BLOCKED_DOMAINS: &[&str] = &[
    // Google / Alphabet ad & analytics networks (not Fonts, Login, Maps, or YouTube video)
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "googletagservices.com",
    "adservice.google.com",
    "adservice.google.com.br",
    "google-analytics.com",
    "analytics.google.com",
    "googletagmanager.com",
    "googleoptimize.com",
    "app-measurement.com",
    "adtrafficquality.google",
    "fundingchoicesmessages.google.com",
    "imasdk.googleapis.com",
    "ads.youtube.com",
    "2mdn.net",
    "admob.com",
    // Content recommendation & native ad networks
    "taboola.com",
    "taboolasyndication.com",
    "outbrain.com",
    "outbrainimg.com",
    "mgid.com",
    "revcontent.com",
    "nativo.com",
    "postrelease.com",
    "zemanta.com",
    "dianomi.com",
    "plista.com",
    "ligatus.com",
    // Major programmatic DSPs, SSPs & ad exchanges
    "criteo.com",
    "criteo.net",
    "pubmatic.com",
    "rubiconproject.com",
    "openx.net",
    "adnxs.com",
    "appnexus.com",
    "amazon-adsystem.com",
    "assoc-amazon.com",
    "advertising.amazon.com",
    "sizmek.com",
    "ads.yahoo.com",
    "adroll.com",
    "nextroll.com",
    "bidswitch.net",
    "casalemedia.com",
    "indexww.com",
    "adsrvr.org",
    "advertising.com",
    "adform.net",
    "adition.com",
    "adkernel.com",
    "adlightning.com",
    "admantx.com",
    "admixer.net",
    "adpushup.com",
    "adrecover.com",
    "adsymptotic.com",
    "adtech.de",
    "adtechus.com",
    "adthrive.com",
    "adzerk.net",
    "adblade.com",
    "adcolony.com",
    "33across.com",
    "3lift.com",
    "triplelift.com",
    "aniview.com",
    "atdmt.com",
    "bidr.io",
    "bidtellect.com",
    "btloader.com",
    "btrll.com",
    "buysellads.com",
    "carbonads.com",
    "carbonads.net",
    "connatix.com",
    "contextweb.com",
    "conversantmedia.com",
    "dotomi.com",
    "emxdgt.com",
    "ezoic.net",
    "fastclick.net",
    "flashtalking.com",
    "gumgum.com",
    "inmobi.com",
    "innovid.com",
    "ipredictive.com",
    "ironsrc.com",
    "kargo.com",
    "lijit.com",
    "mathtag.com",
    "media.net",
    "mediavine.com",
    "mookie1.com",
    "narrativ.com",
    "ogury.com",
    "perfectmarket.com",
    "pub.network",
    "rhythmone.com",
    "richaudience.com",
    "rkdms.com",
    "rtbhouse.com",
    "runative-syndicate.com",
    "seedtag.com",
    "serving-sys.com",
    "sharethrough.com",
    "simpli.fi",
    "sitescout.com",
    "skimresources.com",
    "smartadserver.com",
    "sonobi.com",
    "sovrn.com",
    "spotx.tv",
    "spotxchange.com",
    "springserve.com",
    "stickyadstv.com",
    "tapjoy.com",
    "teads.tv",
    "tremorhub.com",
    "tribalfusion.com",
    "turn.com",
    "undertone.com",
    "unrulymedia.com",
    "vidoomy.com",
    "vungle.com",
    "yieldmo.com",
    "zedo.com",
    // Pop-under / aggressive ad networks
    "popads.net",
    "popcash.net",
    "propellerads.com",
    "exoclick.com",
    // Audience measurement, DMPs, identity graphs & ad verification
    "2o7.net",
    "scorecardresearch.com",
    "quantserve.com",
    "quantcount.com",
    "demdex.net",
    "krxd.net",
    "moatads.com",
    "omtrdc.net",
    "adobedtm.com",
    "tealiumiq.com",
    "everesttech.net",
    "tapad.com",
    "adsafeprotected.com",
    "doubleverify.com",
    "agkn.com",
    "betrad.com",
    "bluekai.com",
    "bounceexchange.com",
    "crwdcntrl.net",
    "exelator.com",
    "eyeota.net",
    "id5-sync.com",
    "imrworldwide.com",
    "intentiq.com",
    "liadm.com",
    "liveintent.com",
    "liveramp.com",
    "rlcdn.com",
    "nexac.com",
    "nielsen.com",
    "owneriq.net",
    "permutive.com",
    "pippio.com",
    "sail-horizon.com",
    "samba.tv",
    "theadex.com",
    "thebrighttag.com",
    "tru.am",
    // Social ad pixels & beacons (non-essential for logins/content)
    "ads-twitter.com",
    "ads-api.twitter.com",
    "analytics.twitter.com",
    "ads.x.com",
    "ads-api.x.com",
    "analytics.x.com",
    "ads.linkedin.com",
    "snap.licdn.com",
    "ads.pinterest.com",
    "ct.pinterest.com",
    "log.pinterest.com",
    "trk.pinterest.com",
    "ads.reddit.com",
    "alb.reddit.com",
    "events.reddit.com",
    "events.redditmedia.com",
    "ads.tiktok.com",
    "analytics.tiktok.com",
    "analytics-sg.tiktok.com",
    "business-api.tiktok.com",
    "log.tiktokv.com",
    "mon.tiktokv.com",
    "tr.snapchat.com",
    "bat.bing.com",
    "bat.bing.net",
    "ads.microsoft.com",
    "c.bing.com",
    "c.msn.com",
    "a.quora.com",
    "q.quora.com",
    "addthis.com",
    "sharethis.com",
    // Session replay, heatmaps, product analytics, mobile attribution & telemetry
    "hotjar.com",
    "hotjar.io",
    "contentsquare.net",
    "clarity.ms",
    "branch.io",
    "appsflyer.com",
    "appsflyersdk.com",
    "adjust.com",
    "kochava.com",
    "singular.net",
    "mixpanel.com",
    "mxpnl.com",
    "segment.io",
    "cdn.segment.com",
    "api.segment.com",
    "events.segment.com",
    "amplitude.com",
    "braze.com",
    "braze.eu",
    "fullstory.com",
    "mouseflow.com",
    "crazyegg.com",
    "inspectlet.com",
    "logrocket.com",
    "logrocket.io",
    "lr-ingest.io",
    "lr-in.com",
    "luckyorange.com",
    "luckyorange.net",
    "smartlook.com",
    "clicktale.net",
    "quantummetric.com",
    "newrelic.com",
    "nr-data.net",
    "sentry.io",
    "browser-intake-datadoghq.com",
    "browser-intake-datadoghq.eu",
    "datadoghq-browser-agent.com",
    "notify.bugsnag.com",
    "sessions.bugsnag.com",
    "cloudflareinsights.com",
    "chartbeat.com",
    "chartbeat.net",
    "parsely.com",
    "kissmetrics.com",
    "kissmetrics.io",
    "heapanalytics.com",
    "clevertap.com",
    "cquotient.com",
    "fpjs.io",
    "fpcdn.io",
    "go-mpulse.net",
    "hs-analytics.net",
    "hsadspixel.net",
    "track.hubspot.com",
    "marketo.net",
    "mktoresp.com",
    "mparticle.com",
    "rudderlabs.com",
    "optimizely.com",
    "cdn.optimizely.com",
    "logx.optimizely.com",
    "edigitalsurvey.com",
    "pendo.io",
    "pingdom.net",
    "pixel.wp.com",
    "stats.wp.com",
    "statcounter.com",
    "mc.yandex.ru",
    "mc.yandex.com",
    "mc.yandex.by",
    "mc.yandex.kz",
    "mc.yandex.com.tr",
    "metrica.yandex.ru",
    "metrica.yandex.com",
    "an.yandex.ru",
    "yandexadexchange.net",
    "yadro.ru",
    "analytics.yahoo.com",
    "udc.yahoo.com",
    "vortex.data.microsoft.com",
    "browser.events.data.microsoft.com",
    "webtrends.com",
    "wt-eu02.net",
    // Brazilian / LATAM ad & DMP networks
    "ads.uol.com.br",
    "ad.uol.com.br",
    "bn.uol.com.br",
    "tm.jsuol.com.br",
    "navdmp.com",
    "tailtarget.com",
];

/// Domains blocked ONLY when requested as third-party subresources (never on
/// their own or sister domains, so logins and first-party apps keep working).
struct ThirdPartyTrackerRule {
    domain: &'static str,
    exempt_initiator_domains: &'static [&'static str],
    path_matcher: Option<fn(&str) -> bool>,
}

const META_EXEMPT_DOMAINS: &[&str] = &[
    "facebook.com",
    "facebook.net",
    "fb.com",
    "instagram.com",
    "messenger.com",
    "meta.com",
    "threads.com",
    "threads.net",
    "whatsapp.com",
    "whatsapp.net",
];

const SNAPCHAT_EXEMPT_DOMAINS: &[&str] = &["snapchat.com", "snap.com"];

const BRAZE_EXEMPT_DOMAINS: &[&str] = &["braze.com", "braze.eu"];

const THIRD_PARTY_ONLY_TRACKERS: &[ThirdPartyTrackerRule] = &[
    ThirdPartyTrackerRule {
        domain: "connect.facebook.net",
        exempt_initiator_domains: META_EXEMPT_DOMAINS,
        path_matcher: Some(is_meta_pixel_path),
    },
    ThirdPartyTrackerRule {
        domain: "pixel.facebook.com",
        exempt_initiator_domains: META_EXEMPT_DOMAINS,
        path_matcher: None,
    },
    ThirdPartyTrackerRule {
        domain: "an.facebook.com",
        exempt_initiator_domains: META_EXEMPT_DOMAINS,
        path_matcher: None,
    },
    ThirdPartyTrackerRule {
        domain: "facebook.com",
        exempt_initiator_domains: META_EXEMPT_DOMAINS,
        path_matcher: Some(is_meta_pixel_path),
    },
    ThirdPartyTrackerRule {
        domain: "sc-static.net",
        exempt_initiator_domains: SNAPCHAT_EXEMPT_DOMAINS,
        path_matcher: Some(is_snapchat_pixel_path),
    },
    ThirdPartyTrackerRule {
        domain: "appboycdn.com",
        exempt_initiator_domains: BRAZE_EXEMPT_DOMAINS,
        path_matcher: None,
    },
];

/// CSS declaration block applied to each cosmetic hiding rule.
const COSMETIC_HIDE_DECLARATION: &str = "{display:none!important;visibility:hidden!important;height:0!important;min-height:0!important;overflow:hidden!important;}";

/// Standard ad-container CSS selectors hidden via cosmetic injection.
const BUILTIN_COSMETIC_SELECTORS: &[&str] = &[
    ".adsbygoogle",
    "ins.adsbygoogle",
    "[data-ad-slot]",
    "[data-ad-client]",
    "[data-ad-unit]",
    "[data-google-query-id]",
    "div[id^=\"google_ads_iframe_\"]",
    "iframe[id^=\"google_ads_iframe_\"]",
    "iframe[src*=\"doubleclick.net\"]",
    "iframe[src*=\"googlesyndication.com\"]",
    "iframe[src*=\"criteo.\"]",
    "iframe[src*=\"adnxs.com\"]",
    "iframe[src*=\"amazon-adsystem.com\"]",
    "#taboola-below-article-thumbnails",
    "[id^=\"taboola-\"]",
    ".trc_related_container",
    ".OUTBRAIN",
    ".ob-widget",
    "[id^=\"outbrain_widget_\"]",
    ".mgbox",
    ".mgid-widget",
    "div[id^=\"MarketGid\"]",
    ".criteo-ad",
    ".teads-inread",
    ".revcontent-widget",
    "#rcjsload",
    "ytd-ad-slot-renderer",
    "ytd-display-ad-renderer",
    "ytd-promoted-sparkles-web-renderer",
    "ytd-banner-promo-renderer",
    "#player-ads",
];

static GLOBAL_ENGINE: OnceLock<RwLock<AdblockEngine>> = OnceLock::new();

/// Access the lazily initialized global [`AdblockEngine`].
///
/// On first access, loads the curated built-in blocklist and best-effort merges
/// user rules from `<config_dir>/adblock-rules.txt` if present.
pub fn global_engine() -> &'static RwLock<AdblockEngine> {
    GLOBAL_ENGINE.get_or_init(|| RwLock::new(AdblockEngine::with_default_user_rules()))
}

static BUILTIN_BLOCKED_SET: OnceLock<FxHashSet<&'static str>> = OnceLock::new();

#[inline]
fn builtin_blocked_set() -> &'static FxHashSet<&'static str> {
    BUILTIN_BLOCKED_SET.get_or_init(|| BUILTIN_BLOCKED_DOMAINS.iter().copied().collect())
}

#[derive(Default)]
struct BoundedHostCounts {
    counts: FxHashMap<Arc<str>, (u64, u64)>,
    lru: BTreeMap<u64, Arc<str>>,
    next_seq: u64,
}

impl BoundedHostCounts {
    fn record(&mut self, host: &str) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if let Some((old_seq, count)) = self.counts.get_mut(host) {
            let prev_seq = *old_seq;
            *old_seq = seq;
            *count = count.saturating_add(1);
            if let Some(key) = self.lru.remove(&prev_seq) {
                self.lru.insert(seq, key);
            }
            return;
        }
        while self.counts.len() >= MAX_TRACKED_HOSTS {
            if let Some((_, oldest_host)) = self.lru.pop_first() {
                self.counts.remove(&oldest_host);
            } else {
                break;
            }
        }
        let host_arc: Arc<str> = Arc::from(host);
        self.counts.insert(host_arc.clone(), (seq, 1));
        self.lru.insert(seq, host_arc);
    }

    fn get(&self, host: &str) -> u64 {
        self.counts.get(host).map(|&(_, count)| count).unwrap_or(0)
    }

    fn reset(&mut self, host: &str) {
        if let Some((seq, _)) = self.counts.remove(host) {
            self.lru.remove(&seq);
            if self.counts.capacity() > self.counts.len().saturating_mul(2) &&
                self.counts.capacity() > 64
            {
                self.counts.shrink_to_fit();
            }
        }
    }
}

/// Pure-Rust ad and tracker blocking engine.
pub struct AdblockEngine {
    user_blocked_domains: FxHashSet<String>,
    exception_domains: FxHashSet<String>,
    allowed_sites: FxHashSet<String>,
    user_cosmetic_selectors: Vec<Arc<str>>,
    user_cosmetic_selector_set: FxHashSet<Arc<str>>,
    cosmetic_exceptions: FxHashSet<String>,
    cached_cosmetic_css: OnceLock<String>,
    total_blocked: AtomicU64,
    blocked_by_host: Mutex<BoundedHostCounts>,
}

impl Default for AdblockEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AdblockEngine {
    /// Create a fresh engine populated with the built-in curated blocklist and
    /// built-in cosmetic selectors (without reading files from disk).
    pub fn new() -> Self {
        let _ = builtin_blocked_set();

        Self {
            user_blocked_domains: FxHashSet::default(),
            exception_domains: FxHashSet::default(),
            allowed_sites: FxHashSet::default(),
            user_cosmetic_selectors: Vec::new(),
            user_cosmetic_selector_set: FxHashSet::default(),
            cosmetic_exceptions: FxHashSet::default(),
            cached_cosmetic_css: OnceLock::new(),
            total_blocked: AtomicU64::new(0),
            blocked_by_host: Mutex::new(BoundedHostCounts::default()),
        }
    }

    /// Create an engine populated with the built-in list plus user rules from
    /// `<config_dir>/adblock-rules.txt` when that file exists.
    pub fn with_default_user_rules() -> Self {
        let mut engine = Self::new();
        if let Some(rules_path) = default_rules_path() {
            match engine.load_rules_from_file(&rules_path) {
                Ok(count) => {
                    if count > 0 {
                        debug!(
                            "Adblocker loaded {count} user rules from {}",
                            rules_path.display()
                        );
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
                Err(err) => {
                    warn!(
                        "Failed to load user adblock rules from {}: {err}",
                        rules_path.display()
                    );
                },
            }
        }
        engine
    }

    /// Determine whether `request_url` should be blocked.
    ///
    /// Runs in O(host label count) with zero regex matching and enforces strict
    /// safety exemptions for top-level document navigations, local/special URLs,
    /// first-party hosts, per-site allowlists, and `@@||` exception rules.
    pub fn should_block(
        &self,
        request_url: &Url,
        initiator_host: Option<&str>,
        is_document_navigation: bool,
    ) -> bool {
        // 1. NEVER block top-level document navigations.
        if is_document_navigation {
            return false;
        }

        // 2. NEVER block non-network / local schemes (`about:`, `data:`, `blob:`, `file:`, etc.).
        if !matches!(request_url.scheme(), "http" | "https" | "ws" | "wss") {
            return false;
        }

        // 3. Dispatch on `url::Host` directly so domains skip `IpAddr::parse`.
        let req_host = match request_url.host() {
            Some(url::Host::Ipv4(ip)) => {
                if ip.is_loopback() || ip.is_unspecified() {
                    return false;
                }
                Cow::Owned(ip.to_string())
            },
            Some(url::Host::Ipv6(ip)) => {
                if ip.is_loopback() ||
                    ip.is_unspecified() ||
                    ip.to_ipv4_mapped()
                        .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
                {
                    return false;
                }
                Cow::Owned(ip.to_string())
            },
            Some(url::Host::Domain(domain)) => {
                let normalized = normalize_host(domain);
                if normalized.is_empty() || is_local_domain_name(&normalized) {
                    return false;
                }
                normalized
            },
            None => return false,
        };

        // 4. Check block candidates FIRST (~85-95% of subresources return false here
        // without paying `is_first_party_host` / `reg_suffix` / `allowed_sites` / `exception_domains`).
        let in_blocked_domains = matches_static_domain_set(builtin_blocked_set(), &req_host) ||
            (!self.user_blocked_domains.is_empty() &&
                matches_domain_set(&self.user_blocked_domains, &req_host));

        let third_party_rule = if in_blocked_domains {
            None
        } else {
            let mut matched_rule = None;
            for rule in THIRD_PARTY_ONLY_TRACKERS {
                if host_matches_domain(&req_host, rule.domain) {
                    matched_rule = Some(rule);
                    break;
                }
            }
            let Some(rule) = matched_rule else {
                return false;
            };
            Some(rule)
        };

        // 5. NEVER block first-party host matches or per-site allowlisted pages.
        let norm_initiator = initiator_host.map(normalize_host).filter(|h| !h.is_empty());
        if let Some(ref init_host) = norm_initiator {
            if is_first_party_host(&req_host, init_host) {
                return false;
            }
            if !self.allowed_sites.is_empty() && matches_domain_set(&self.allowed_sites, init_host)
            {
                return false;
            }
        }

        // 6. Explicit `@@||allow.com^` exception rules override all block rules.
        if !self.exception_domains.is_empty() &&
            matches_domain_set(&self.exception_domains, &req_host)
        {
            return false;
        }

        if let Some(rule) = third_party_rule {
            let is_exempt = norm_initiator.as_deref().is_some_and(|init_host| {
                rule.exempt_initiator_domains
                    .iter()
                    .any(|exempt| host_matches_domain(init_host, exempt))
            });
            if is_exempt {
                return false;
            }
            return rule
                .path_matcher
                .is_none_or(|matcher| matcher(request_url.path()));
        }

        true
    }

    /// Check whether `request_url` should be blocked and, if so, increment the
    /// live global and per-host block counters.
    pub fn should_block_and_record(
        &self,
        request_url: &Url,
        initiator_host: Option<&str>,
        is_document_navigation: bool,
    ) -> bool {
        if self.should_block(request_url, initiator_host, is_document_navigation) {
            self.record_blocked(initiator_host);
            true
        } else {
            false
        }
    }

    /// Record a blocked request in the global counter and (when present) the
    /// initiator page host's counter.
    pub fn record_blocked(&self, page_host: Option<&str>) {
        self.total_blocked.fetch_add(1, Ordering::Relaxed);
        if let Some(raw_host) = page_host {
            let host = normalize_host(raw_host);
            if !host.is_empty() {
                let mut counts = self
                    .blocked_by_host
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                counts.record(host.as_ref());
            }
        }
    }

    /// Add `host` to the per-site allowlist (disables blocking on that site).
    pub fn allow_site(&mut self, host: &str) {
        let normalized = normalize_host(host);
        if !normalized.is_empty() {
            self.allowed_sites.insert(normalized.into_owned());
        }
    }

    /// Remove `host` from the per-site allowlist (re-enables blocking on that site).
    pub fn disallow_site(&mut self, host: &str) {
        let normalized = normalize_host(host);
        if !normalized.is_empty() {
            self.allowed_sites.remove(normalized.as_ref());
        }
    }

    /// Return `true` if `host` (or a parent domain of `host`) is on the per-site
    /// allowlist.
    pub fn is_site_allowed(&self, host: &str) -> bool {
        let normalized = normalize_host(host);
        if normalized.is_empty() {
            return false;
        }
        matches_domain_set(&self.allowed_sites, &normalized)
    }

    /// Snapshot the currently allowlisted site hosts in sorted order.
    pub fn allowed_sites(&self) -> Vec<String> {
        let mut sites: Vec<String> = self.allowed_sites.iter().cloned().collect();
        sites.sort();
        sites
    }

    /// Total number of requests blocked by this engine instance.
    pub fn total_blocked(&self) -> u64 {
        self.total_blocked.load(Ordering::Relaxed)
    }

    /// Number of requests blocked while loading `page_host`.
    pub fn blocked_for_host(&self, page_host: &str) -> u64 {
        let normalized = normalize_host(page_host);
        if normalized.is_empty() {
            return 0;
        }
        let counts = self
            .blocked_by_host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        counts.get(normalized.as_ref())
    }

    /// Reset the blocked-request counter for `page_host` (e.g. on navigation).
    pub fn reset_host_count(&self, page_host: &str) {
        let normalized = normalize_host(page_host);
        if normalized.is_empty() {
            return;
        }
        let mut counts = self
            .blocked_by_host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        counts.reset(normalized.as_ref());
    }

    /// Build a compact pure-CSS stylesheet hiding standard ad containers and any
    /// global cosmetic rules loaded from `adblock-rules.txt`.
    ///
    /// Built-in selectors are emitted in their own rule and each user selector is
    /// emitted as an isolated rule so a single malformed user selector can never
    /// cause the CSS parser to discard the built-in selectors or other user rules.
    ///
    /// Suitable for injection via Servo's `UserContentManager`.
    pub fn cosmetic_hide_css(&self) -> String {
        self.cached_cosmetic_css
            .get_or_init(|| self.build_cosmetic_hide_css())
            .clone()
    }

    fn build_cosmetic_hide_css(&self) -> String {
        let mut css = String::new();
        let mut wrote_builtin = false;
        for &selector in BUILTIN_COSMETIC_SELECTORS {
            if self.cosmetic_exceptions.contains(selector) {
                continue;
            }
            if wrote_builtin {
                css.push(',');
            }
            css.push_str(selector);
            wrote_builtin = true;
        }
        if wrote_builtin {
            css.push_str(COSMETIC_HIDE_DECLARATION);
        }
        for selector in &self.user_cosmetic_selectors {
            if !self.cosmetic_exceptions.contains(selector.as_ref()) {
                if !css.is_empty() {
                    css.push('\n');
                }
                css.push_str(selector);
                css.push_str(COSMETIC_HIDE_DECLARATION);
            }
        }
        css
    }

    /// Parse and merge filter rules from text.
    ///
    /// Supported syntax:
    /// - `||domain.com^` (ABP domain block rule; broad modifiers like `$third-party`,
    ///   `$3p`, `$all`, and `$important` are accepted, while unsupported options are
    ///   rejected to avoid over-blocking)
    /// - `@@||allow.com^` (ABP domain exception rule)
    /// - `0.0.0.0 domain` / `127.0.0.1 domain` (hosts-file block rule)
    /// - `##.css-selector` (global cosmetic hide rule)
    /// - `#@#.css-selector` (global cosmetic exception rule)
    /// - `# ...`, `! ...`, `[Adblock ...]` comments / headers
    ///
    /// Returns the number of rules added.
    pub fn load_rules_str(&mut self, content: &str) -> usize {
        let mut added = 0usize;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('!') || line.starts_with('[') {
                continue;
            }

            // Global cosmetic hide rule: `##.ad-container`
            if let Some(selector) = line.strip_prefix("##") {
                let selector = selector.trim();
                if is_safe_css_selector(selector) {
                    self.cosmetic_exceptions.remove(selector);
                    if !BUILTIN_COSMETIC_SELECTORS.contains(&selector) &&
                        !self.user_cosmetic_selector_set.contains(selector)
                    {
                        let shared: Arc<str> = Arc::from(selector);
                        self.user_cosmetic_selector_set.insert(shared.clone());
                        self.user_cosmetic_selectors.push(shared);
                    }
                    added += 1;
                }
                continue;
            }

            // Global cosmetic exception rule: `#@#.ad-container`
            if let Some(selector) = line.strip_prefix("#@#") {
                let selector = selector.trim();
                if is_safe_css_selector(selector) {
                    self.cosmetic_exceptions.insert(selector.to_owned());
                    added += 1;
                }
                continue;
            }

            // `#` comment (checked after `##` and `#@#`).
            if line.starts_with('#') {
                continue;
            }

            // Ignore domain-scoped cosmetic rules (`site.com##.foo`) so they do
            // not leak into the global stylesheet.
            if line.contains("##") || line.contains("#@#") || line.contains("#?#") {
                continue;
            }

            // ABP exception rule: `@@||allow.com^`
            if let Some(rest) = line.strip_prefix("@@||") {
                if let Some(domain) = parse_abp_domain(rest) {
                    self.exception_domains.insert(domain);
                    added += 1;
                }
                continue;
            }

            // ABP domain block rule: `||domain.com^`
            if let Some(rest) = line.strip_prefix("||") {
                if let Some(domain) = parse_abp_domain(rest) {
                    if !builtin_blocked_set().contains(domain.as_str()) {
                        self.user_blocked_domains.insert(domain);
                    }
                    added += 1;
                }
                continue;
            }

            // Hosts-file syntax: `0.0.0.0 tracker.example` / `127.0.0.1 tracker.example`
            let without_comment = line.split('#').next().unwrap_or("").trim();
            let mut tokens = without_comment.split_whitespace();
            if let Some(first) = tokens.next() &&
                matches!(first, "0.0.0.0" | "127.0.0.1" | "::" | "::1")
            {
                for host_token in tokens {
                    if let Some(domain) = parse_hosts_domain(host_token) {
                        if !builtin_blocked_set().contains(domain.as_str()) {
                            self.user_blocked_domains.insert(domain);
                        }
                        added += 1;
                    }
                }
            }
        }

        if added > 0 {
            self.cached_cosmetic_css = OnceLock::new();
        }

        added
    }

    /// Load and merge rules from a specific file path.
    pub fn load_rules_from_file(&mut self, path: &Path) -> std::io::Result<usize> {
        let content = fs::read_to_string(path)?;
        Ok(self.load_rules_str(&content))
    }

    /// Load and merge rules from `<config_dir>/adblock-rules.txt`.
    pub fn load_rules_from_config_dir(&mut self, config_dir: &Path) -> std::io::Result<usize> {
        self.load_rules_from_file(&config_dir.join(USER_RULES_FILENAME))
    }

    /// Number of domains currently in the block set (built-in + user rules).
    pub fn blocked_domain_count(&self) -> usize {
        builtin_blocked_set().len() + self.user_blocked_domains.len()
    }

    /// Number of domains currently in the `@@||` exception set.
    pub fn exception_domain_count(&self) -> usize {
        self.exception_domains.len()
    }
}

/// Evaluate an outgoing Servo [`Request`] against the global adblock engine and
/// record a hit in the live counters when blocked.
///
/// Always returns `false` for `Destination::Document` navigations.
pub fn check_and_record_request(request: &Request) -> bool {
    if request.destination == Destination::Document {
        return false;
    }
    let Some(claimed_url) = request.url_list.last() else {
        return false;
    };
    let current_url = claimed_url.url();
    let initiator = initiator_host_from_request(request);
    let engine = global_engine()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.should_block_and_record(current_url.as_url(), initiator.as_deref(), false)
}

/// Extract the initiator page host from a Servo [`Request`], preferring
/// `request.origin` and falling back to `request.referrer`.
pub fn initiator_host_from_request(request: &Request) -> Option<Cow<'_, str>> {
    match &request.origin {
        Origin::Origin(ImmutableOrigin::Tuple(_, host, _)) => match host {
            Host::Domain(domain) => Some(Cow::Borrowed(domain.as_str())),
            Host::Ipv4(ip) => Some(Cow::Owned(ip.to_string())),
            Host::Ipv6(ip) => Some(Cow::Owned(ip.to_string())),
        },
        _ => request
            .referrer
            .to_url()
            .and_then(|url| url.host_str())
            .map(Cow::Borrowed),
    }
}

/// Convenience wrapper for [`AdblockEngine::should_block`] on [`global_engine`].
pub fn should_block(
    request_url: &Url,
    initiator_host: Option<&str>,
    is_document_navigation: bool,
) -> bool {
    let engine = global_engine()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.should_block(request_url, initiator_host, is_document_navigation)
}

/// Convenience wrapper for [`AdblockEngine::allow_site`] on [`global_engine`].
pub fn allow_site(host: &str) {
    let mut engine = global_engine()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.allow_site(host);
}

/// Convenience wrapper for [`AdblockEngine::disallow_site`] on [`global_engine`].
pub fn disallow_site(host: &str) {
    let mut engine = global_engine()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.disallow_site(host);
}

/// Convenience wrapper for [`AdblockEngine::is_site_allowed`] on [`global_engine`].
pub fn is_site_allowed(host: &str) -> bool {
    let engine = global_engine()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.is_site_allowed(host)
}

/// Convenience wrapper for [`AdblockEngine::total_blocked`] on [`global_engine`].
pub fn total_blocked() -> u64 {
    let engine = global_engine()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.total_blocked()
}

/// Convenience wrapper for [`AdblockEngine::blocked_for_host`] on [`global_engine`].
pub fn blocked_for_host(page_host: &str) -> u64 {
    let engine = global_engine()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.blocked_for_host(page_host)
}

/// Convenience wrapper for [`AdblockEngine::reset_host_count`] on [`global_engine`].
pub fn reset_host_count(page_host: &str) {
    let engine = global_engine()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.reset_host_count(page_host);
}

/// Convenience wrapper for [`AdblockEngine::cosmetic_hide_css`] on [`global_engine`].
pub fn cosmetic_hide_css() -> String {
    let engine = global_engine()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.cosmetic_hide_css()
}

/// Load additional user rules from `<config_dir>/adblock-rules.txt` into [`global_engine`].
pub fn load_user_rules_from_dir(config_dir: &Path) -> std::io::Result<usize> {
    let mut engine = global_engine()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    engine.load_rules_from_config_dir(config_dir)
}

/// Resolve the default platform `<config_dir>/adblock-rules.txt` path matching
/// servoshell's config directory convention (`<os_config_dir>/<PRODUCT_NAME>`).
pub fn default_rules_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join(USER_RULES_FILENAME))
}

fn default_config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join(PRODUCT_NAME)
        })
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|appdata| PathBuf::from(appdata).join(PRODUCT_NAME))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            let path = PathBuf::from(xdg);
            if path.is_absolute() {
                return Some(path.join(PRODUCT_NAME));
            }
        }
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config").join(PRODUCT_NAME))
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        None
    }
}

#[inline]
fn normalize_host(raw: &str) -> Cow<'_, str> {
    let trimmed = raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        Cow::Borrowed(trimmed)
    }
}

fn has_pub_domains() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if embedder_traits::resources::_inventory::iter::<embedder_traits::resources::ResourceReader>
            .into_iter()
            .next()
            .is_none()
        {
            return false;
        }
        std::panic::catch_unwind(|| {
            let _ = net_traits::pub_domains::reg_suffix("example.com");
        })
        .is_ok()
    })
}

fn fallback_registrable_domain(normalized_host: &str) -> &str {
    let mut dot_positions = normalized_host.rmatch_indices('.').map(|(idx, _)| idx);
    let Some(last_dot) = dot_positions.next() else {
        return normalized_host;
    };
    let Some(second_last_dot) = dot_positions.next() else {
        return normalized_host;
    };
    let tld = &normalized_host[last_dot + 1..];
    let sld = &normalized_host[second_last_dot + 1..last_dot];
    let is_common_two_label_suffix = tld.len() == 2 &&
        matches!(
            sld,
            "ac" | "co" | "com" | "edu" | "gov" | "mil" | "net" | "org"
        );
    if is_common_two_label_suffix {
        if let Some(third_last_dot) = dot_positions.next() {
            return &normalized_host[third_last_dot + 1..];
        }
        return normalized_host;
    }
    &normalized_host[second_last_dot + 1..]
}

fn registrable_domain(normalized_host: &str) -> &str {
    if normalized_host.is_empty() || normalized_host.parse::<IpAddr>().is_ok() {
        return normalized_host;
    }
    if has_pub_domains() {
        let reg = net_traits::pub_domains::reg_suffix(normalized_host);
        if !reg.is_empty() {
            return reg;
        }
    }
    fallback_registrable_domain(normalized_host)
}

fn is_first_party_host(req_host: &str, init_host: &str) -> bool {
    if req_host == init_host {
        return true;
    }
    if req_host.is_empty() || init_host.is_empty() {
        return false;
    }
    if req_host.parse::<IpAddr>().is_ok() || init_host.parse::<IpAddr>().is_ok() {
        return false;
    }
    registrable_domain(req_host) == registrable_domain(init_host)
}

#[inline]
pub(crate) fn is_local_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback() ||
                ip.is_unspecified() ||
                ip.to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        },
        Some(url::Host::Domain(domain)) => is_local_domain_name(&normalize_host(domain)),
        None => true,
    }
}

#[inline]
fn is_local_domain_name(normalized_host: &str) -> bool {
    normalized_host == "localhost" || normalized_host.ends_with(".localhost")
}

#[inline]
fn is_local_host_name(normalized_host: &str) -> bool {
    if is_local_domain_name(normalized_host) {
        return true;
    }
    if let Ok(ip) = normalized_host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
            IpAddr::V6(v6) => {
                v6.is_loopback() ||
                    v6.is_unspecified() ||
                    v6.to_ipv4_mapped()
                        .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
            },
        };
    }
    false
}

/// O(host label count) suffix matching against a domain set.
#[inline]
fn matches_domain_set(set: &FxHashSet<String>, normalized_host: &str) -> bool {
    if normalized_host.is_empty() || set.is_empty() {
        return false;
    }
    let mut candidate = normalized_host;
    loop {
        if set.contains(candidate) {
            return true;
        }
        match candidate.find('.') {
            Some(dot_idx) => candidate = &candidate[dot_idx + 1..],
            None => return false,
        }
    }
}

#[inline]
fn matches_static_domain_set(set: &FxHashSet<&'static str>, normalized_host: &str) -> bool {
    if normalized_host.is_empty() || set.is_empty() {
        return false;
    }
    let mut candidate = normalized_host;
    loop {
        if set.contains(candidate) {
            return true;
        }
        match candidate.find('.') {
            Some(dot_idx) => candidate = &candidate[dot_idx + 1..],
            None => return false,
        }
    }
}

#[inline]
fn host_matches_domain(normalized_host: &str, domain: &str) -> bool {
    if normalized_host == domain {
        return true;
    }
    normalized_host
        .strip_suffix(domain)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

#[inline]
fn contains_ascii_icase(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

#[inline]
fn is_meta_pixel_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.eq_ignore_ascii_case(b"/tr") ||
        (bytes.len() >= 4 && bytes[..4].eq_ignore_ascii_case(b"/tr/")) ||
        contains_ascii_icase(bytes, b"/fbevents") ||
        contains_ascii_icase(bytes, b"/signals/") ||
        contains_ascii_icase(bytes, b"/privacy_sandbox/pixel/")
}

#[inline]
fn is_snapchat_pixel_path(path: &str) -> bool {
    contains_ascii_icase(path.as_bytes(), b"/scevent")
}

#[inline]
fn is_supported_abp_option(option: &str) -> bool {
    let option = option.trim();
    option.eq_ignore_ascii_case("third-party") ||
        option.eq_ignore_ascii_case("3p") ||
        option.eq_ignore_ascii_case("all") ||
        option.eq_ignore_ascii_case("important")
}

fn parse_abp_domain(rest: &str) -> Option<String> {
    let mut parts = rest.splitn(2, '$');
    let before_options = parts.next()?.trim();
    if let Some(options) = parts.next() {
        let trimmed_options = options.trim();
        if trimmed_options.is_empty() || !trimmed_options.split(',').all(is_supported_abp_option) {
            return None;
        }
    }
    // Strip standard ABP domain-end anchors (`^`, `|`, trailing `/`).
    let candidate = before_options.trim_end_matches(['^', '|', '/']);
    // Skip path-specific or wildcard rules rather than over-blocking a whole domain.
    if candidate.contains('/') || candidate.contains('*') || candidate.contains('^') {
        return None;
    }
    validate_domain_rule(candidate)
}

fn parse_hosts_domain(token: &str) -> Option<String> {
    let normalized = normalize_host(token);
    if matches!(
        normalized.as_ref(),
        "localhost" |
            "localhost.localdomain" |
            "local" |
            "broadcasthost" |
            "ip6-localhost" |
            "ip6-loopback" |
            "ip6-localnet" |
            "ip6-mcastprefix" |
            "ip6-allnodes" |
            "ip6-allrouters" |
            "ip6-allhosts"
    ) {
        return None;
    }
    validate_domain_rule(&normalized)
}

fn validate_domain_rule(raw: &str) -> Option<String> {
    let normalized = normalize_host(raw);
    if normalized.is_empty() ||
        !normalized.contains('.') ||
        normalized.starts_with('.') ||
        normalized.contains("..") ||
        is_local_host_name(&normalized)
    {
        return None;
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        return None;
    }
    Some(normalized.into_owned())
}

fn is_safe_css_selector(selector: &str) -> bool {
    if selector.is_empty() || selector.len() > 256 {
        return false;
    }
    let bytes = selector.as_bytes();
    if bytes
        .iter()
        .any(|&b| matches!(b, b'{' | b'}' | b';' | b'\0' | b'\r' | b'\n'))
    {
        return false;
    }
    !(contains_ascii_icase(bytes, b"</style") ||
        contains_ascii_icase(bytes, b":has-text") ||
        contains_ascii_icase(bytes, b":-abp-") ||
        contains_ascii_icase(bytes, b":upward") ||
        contains_ascii_icase(bytes, b":xpath"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).expect("valid test URL")
    }

    #[test]
    fn curated_blocklist_has_broad_coverage() {
        let engine = AdblockEngine::new();
        assert!(
            engine.blocked_domain_count() >= 120,
            "expected at least 120 curated blocked domains, got {}",
            engine.blocked_domain_count()
        );
    }

    #[test]
    fn blocks_exact_host_and_subdomains() {
        let engine = AdblockEngine::new();

        // Exact match
        assert!(engine.should_block(
            &url("https://doubleclick.net/ad.js"),
            Some("news.example.com"),
            false,
        ));
        // Deep subdomain match
        assert!(engine.should_block(
            &url("https://sub.doubleclick.net/pagead/ads"),
            Some("news.example.com"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js"),
            Some("news.example.com"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://bam.nr-data.net/1/abc"),
            Some("app.example.com"),
            false,
        ));
        // Case-insensitive + FQDN trailing dot
        assert!(engine.should_block(
            &url("https://SUB.DOUBLECLICK.NET./pixel.gif"),
            Some("news.example.com"),
            false,
        ));
        // Must NOT false-match partial label suffixes
        assert!(!engine.should_block(
            &url("https://notdoubleclick.net/script.js"),
            Some("news.example.com"),
            false,
        ));
    }

    #[test]
    fn facebook_connect_blocked_only_for_third_party() {
        let engine = AdblockEngine::new();

        // Third-party pixel/tracker paths are blocked
        assert!(engine.should_block(
            &url("https://connect.facebook.net/en_US/fbevents.js"),
            Some("shop.example.com"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://connect.facebook.net/signals/config/123456"),
            Some("shop.example.com"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://connect.facebook.net/tr?id=123456"),
            Some("shop.example.com"),
            false,
        ));
        // Third-party Facebook Login SDK (`sdk.js`) remains allowed
        assert!(!engine.should_block(
            &url("https://connect.facebook.net/en_US/sdk.js"),
            Some("shop.example.com"),
            false,
        ));
        assert!(!engine.should_block(
            &url("https://connect.facebook.net/en_US/sdk.js"),
            None,
            false,
        ));
        // First-party / Meta sister domains (including WhatsApp) remain allowed
        assert!(!engine.should_block(
            &url("https://connect.facebook.net/en_US/fbevents.js"),
            Some("www.facebook.com"),
            false,
        ));
        assert!(!engine.should_block(
            &url("https://connect.facebook.net/en_US/sdk.js"),
            Some("www.instagram.com"),
            false,
        ));
        assert!(!engine.should_block(
            &url("https://connect.facebook.net/en_US/fbevents.js"),
            Some("web.whatsapp.com"),
            false,
        ));
        assert!(!engine.should_block(
            &url("https://pixel.facebook.com/tr"),
            Some("media.whatsapp.net"),
            false,
        ));
        assert!(!engine.should_block(
            &url("https://www.facebook.com/v18.0/dialog/oauth"),
            Some("shop.example.com"),
            true,
        ));
    }

    #[test]
    fn same_site_subdomains_are_treated_as_first_party() {
        let engine = AdblockEngine::new();

        for (request, initiator) in [
            (
                "https://cdn.amplitude.com/libs/amplitude.js",
                "app.amplitude.com",
            ),
            (
                "https://js-agent.newrelic.com/nr-spa.min.js",
                "one.newrelic.com",
            ),
            (
                "https://cdn.segment.com/analytics.js/v1/key/analytics.min.js",
                "app.segment.com",
            ),
            (
                "https://static.hotjar.com/c/hotjar-123.js",
                "insights.hotjar.com",
            ),
            ("https://api.mixpanel.com/track", "mixpanel.com"),
            ("https://ads.uol.com.br/banner.js", "noticias.uol.com.br"),
        ] {
            assert!(
                !engine.should_block(&url(request), Some(initiator), false),
                "same-site first-party subdomain must not be blocked: {request} on {initiator}"
            );
        }

        // Cross-site requests to those tracker domains stay blocked.
        assert!(engine.should_block(
            &url("https://cdn.amplitude.com/libs/amplitude.js"),
            Some("shop.example.com"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://ads.uol.com.br/banner.js"),
            Some("other.com.br"),
            false,
        ));
    }

    #[test]
    fn rejects_unsupported_abp_options_and_isolates_cosmetic_rules() {
        let mut engine = AdblockEngine::new();
        let rules = r#"
            ||allowed-3p.example^$3p,important
            ||allowed-all.example^$all
            ||badfilter-example.example^$badfilter
            ||googleapis.com^$ping
            ||youtube.com^$beacon
            ||cdn.example.org^$image
            ||scripts.example.org^$script
            ||csp.example.org^$csp=script-src 'none'
            ||redir.example.org^$redirect=noopjs
            ||param.example.org^$removeparam=utm_source
            @@||doubleclick.net^$image
            ##div:has-text(Sponsored)
            ##div:-abp-contains(Ad)
            ##div:upward(2)
            ##div:xpath(//div)
            ##div[unclosed
            ##.isolated-user-ad
        "#;
        engine.load_rules_str(rules);

        assert!(engine.should_block(
            &url("https://allowed-3p.example/a.js"),
            Some("site.example"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://allowed-all.example/a.js"),
            Some("site.example"),
            false,
        ));
        for must_not_block in [
            "https://badfilter-example.example/a.js",
            "https://googleapis.com/a.js",
            "https://youtube.com/a.js",
            "https://cdn.example.org/a.js",
            "https://scripts.example.org/a.js",
            "https://csp.example.org/a.js",
            "https://redir.example.org/a.js",
            "https://param.example.org/a.js",
        ] {
            assert!(
                !engine.should_block(&url(must_not_block), Some("site.example"), false),
                "unsupported $option rule must be rejected: {must_not_block}"
            );
        }
        // `@@||doubleclick.net^$image` must be rejected so scripts remain blocked.
        assert!(engine.should_block(
            &url("https://doubleclick.net/ad.js"),
            Some("site.example"),
            false,
        ));

        let css = engine.cosmetic_hide_css();
        assert!(!css.contains(":has-text"));
        assert!(!css.contains(":-abp-"));
        assert!(!css.contains(":upward"));
        assert!(!css.contains(":xpath"));
        // Built-in selectors are in their own rule separated from each user rule.
        let lines: Vec<&str> = css.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains(".adsbygoogle"));
        assert!(!lines[0].contains(".isolated-user-ad"));
        assert!(!lines[0].contains("div[unclosed"));
        assert!(lines[1].starts_with("div[unclosed{"));
        assert!(lines[2].starts_with(".isolated-user-ad{"));
    }

    #[test]
    fn should_block_without_record_leaves_counters_untouched() {
        let engine = AdblockEngine::new();
        assert!(engine.should_block(
            &url("https://doubleclick.net/ad.js"),
            Some("private.example.com"),
            false,
        ));
        assert_eq!(engine.total_blocked(), 0);
        assert_eq!(engine.blocked_for_host("private.example.com"), 0);
    }

    #[test]
    fn never_blocks_document_navigations_first_party_or_local_urls() {
        let engine = AdblockEngine::new();

        // Top-level document navigation to a blocked domain is NEVER blocked
        assert!(!engine.should_block(
            &url("https://doubleclick.net/landing"),
            Some("news.example.com"),
            true,
        ));
        assert!(
            !engine.should_block(&url("https://googleadservices.com/pagead/aclk"), None, true,)
        );

        // First-party host match is NEVER blocked
        assert!(!engine.should_block(
            &url("https://doubleclick.net/assets/app.js"),
            Some("doubleclick.net"),
            false,
        ));
        assert!(!engine.should_block(
            &url("https://www.doubleclick.net/assets/app.js"),
            Some("doubleclick.net"),
            false,
        ));

        // Localhost, loopback IPs, and non-network schemes are NEVER blocked
        for safe_url in [
            "http://localhost:3000/ads.js",
            "http://sub.localhost:8080/tracker.js",
            "http://127.0.0.1:8000/doubleclick.js",
            "http://[::1]:9000/analytics.js",
            "about:blank",
            "data:text/javascript,console.log(1)",
            "blob:https://doubleclick.net/1234-5678",
            "file:///tmp/ad.html",
        ] {
            assert!(
                !engine.should_block(&url(safe_url), Some("example.com"), false),
                "expected safe URL not to be blocked: {safe_url}"
            );
        }
    }

    #[test]
    fn preserves_logins_cdns_youtube_fonts_stripe_and_alugue() {
        let engine = AdblockEngine::new();

        for essential_url in [
            "https://alugue.io/assets/app.js",
            "https://api.alugue.io/v1/listings",
            "https://fonts.googleapis.com/css2?family=Inter",
            "https://fonts.gstatic.com/s/inter/v18/font.woff2",
            "https://r3---sn-abc123.googlevideo.com/videoplayback?id=1",
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg",
            "https://js.stripe.com/v3/",
            "https://checkout.stripe.com/c/pay/cs_test",
            "https://accounts.google.com/gsi/client",
            "https://cdn.jsdelivr.net/npm/lit@3/index.js",
            "https://cdnjs.cloudflare.com/ajax/libs/dompurify/3.0.0/purify.min.js",
        ] {
            assert!(
                !engine.should_block(&url(essential_url), Some("alugue.io"), false),
                "essential URL must never be blocked: {essential_url}"
            );
        }
    }

    #[test]
    fn per_site_allowlist_works() {
        let mut engine = AdblockEngine::new();
        let ad_url = url("https://doubleclick.net/ad.js");

        assert!(!engine.is_site_allowed("example.com"));
        assert!(engine.should_block(&ad_url, Some("example.com"), false));

        engine.allow_site("Example.COM.");
        assert!(engine.is_site_allowed("example.com"));
        assert!(engine.is_site_allowed("sub.example.com"));
        assert!(!engine.should_block(&ad_url, Some("example.com"), false));
        assert!(!engine.should_block(&ad_url, Some("www.example.com"), false));
        // Other sites remain protected
        assert!(engine.should_block(&ad_url, Some("other.org"), false));

        engine.disallow_site("example.com");
        assert!(!engine.is_site_allowed("example.com"));
        assert!(engine.should_block(&ad_url, Some("example.com"), false));
    }

    #[test]
    fn parses_abp_block_exception_hosts_and_cosmetic_rules() {
        let mut engine = AdblockEngine::new();
        let rules = r#"
            ! ABP comment
            # Hosts comment
            [Adblock Plus 2.0]
            ||custom-tracker.example^
            ||metrics.partner.example^$third-party
            @@||safe.doubleclick.net^
            @@||custom-allow.example^
            0.0.0.0 hosts-ad.example
            127.0.0.1 second-hosts.example third-hosts.example # inline comment
            0.0.0.0 localhost
            ##.my-custom-ad-banner
            ##[data-sponsored-box]
            #@#.ob-widget
            site.example##.site-only-sidebar
            ##.evil{background:red}
        "#;

        let loaded = engine.load_rules_str(rules);
        assert!(loaded >= 10, "expected >=10 rules loaded, got {loaded}");

        // ABP `||domain^` rules
        assert!(engine.should_block(
            &url("https://custom-tracker.example/t.js"),
            Some("news.example"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://a.metrics.partner.example/ping"),
            Some("news.example"),
            false,
        ));

        // `@@||` exception overrides built-in `doubleclick.net` block
        assert!(!engine.should_block(
            &url("https://safe.doubleclick.net/ok.js"),
            Some("news.example"),
            false,
        ));
        assert!(!engine.should_block(
            &url("https://sub.safe.doubleclick.net/ok.js"),
            Some("news.example"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://other.doubleclick.net/ad.js"),
            Some("news.example"),
            false,
        ));

        // Hosts-file rules
        assert!(engine.should_block(
            &url("https://hosts-ad.example/banner.png"),
            Some("news.example"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://sub.second-hosts.example/x"),
            Some("news.example"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://third-hosts.example/y"),
            Some("news.example"),
            false,
        ));
        // `0.0.0.0 localhost` must be ignored
        assert!(!engine.should_block(
            &url("http://localhost:8080/app.js"),
            Some("news.example"),
            false,
        ));

        // Cosmetic rules
        let css = engine.cosmetic_hide_css();
        assert!(css.contains(".adsbygoogle"));
        assert!(css.contains("[data-ad-slot]"));
        assert!(css.contains("ins.adsbygoogle"));
        assert!(css.contains("#taboola-below-article-thumbnails"));
        assert!(css.contains(".OUTBRAIN"));
        assert!(css.contains(".my-custom-ad-banner"));
        assert!(css.contains("[data-sponsored-box]"));
        assert!(css.contains("display:none!important"));
        // Cosmetic exception removed `.ob-widget`
        assert!(!css.contains(".ob-widget"));
        // Domain-scoped & unsafe CSS injection selectors were ignored
        assert!(!css.contains(".site-only-sidebar"));
        assert!(!css.contains("background:red"));
    }

    #[test]
    fn loads_rules_from_config_dir_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join(USER_RULES_FILENAME),
            "||file-blocked.example^\n0.0.0.0 file-hosts.example\n##.file-ad-slot\n",
        )
        .expect("write rules file");

        let mut engine = AdblockEngine::new();
        let count = engine
            .load_rules_from_config_dir(dir.path())
            .expect("load rules");
        assert_eq!(count, 3);
        assert!(engine.should_block(
            &url("https://file-blocked.example/x.js"),
            Some("site.example"),
            false,
        ));
        assert!(engine.should_block(
            &url("https://file-hosts.example/y.js"),
            Some("site.example"),
            false,
        ));
        assert!(engine.cosmetic_hide_css().contains(".file-ad-slot"));
    }

    #[test]
    fn tracks_and_resets_live_counters() {
        let engine = AdblockEngine::new();
        let ad = url("https://doubleclick.net/ad.js");
        let tracker = url("https://hotjar.com/h.js");
        let ok = url("https://alugue.io/app.js");

        assert_eq!(engine.total_blocked(), 0);
        assert_eq!(engine.blocked_for_host("news.example.com"), 0);

        assert!(engine.should_block_and_record(&ad, Some("News.Example.Com."), false));
        assert!(engine.should_block_and_record(&tracker, Some("news.example.com"), false));
        assert!(!engine.should_block_and_record(&ok, Some("news.example.com"), false));
        assert!(engine.should_block_and_record(&ad, Some("blog.example.org"), false));

        assert_eq!(engine.total_blocked(), 3);
        assert_eq!(engine.blocked_for_host("news.example.com"), 2);
        assert_eq!(engine.blocked_for_host("blog.example.org"), 1);

        engine.reset_host_count("news.example.com");
        assert_eq!(engine.blocked_for_host("news.example.com"), 0);
        assert_eq!(engine.blocked_for_host("blog.example.org"), 1);
        assert_eq!(engine.total_blocked(), 3);
    }

    #[test]
    fn curated_blocklist_entries_are_normalized_and_unique() {
        let mut seen = FxHashSet::default();
        for &domain in BUILTIN_BLOCKED_DOMAINS {
            assert_eq!(
                validate_domain_rule(domain).as_deref(),
                Some(domain),
                "built-in domain must be normalized and valid: {domain}"
            );
            assert!(
                seen.insert(domain),
                "duplicate domain in BUILTIN_BLOCKED_DOMAINS: {domain}"
            );
        }
    }

    #[test]
    fn blocks_major_ad_and_tracker_networks() {
        let engine = AdblockEngine::new();

        for tracker_url in [
            // Google Ads / DoubleClick / GPT / Measurement
            "https://securepubads.g.doubleclick.net/tag/js/gpt.js",
            "https://www.googletagservices.com/tag/js/gpt.js",
            "https://adservice.google.com.br/adsid/integrator.js",
            "https://app-measurement.com/a",
            // Meta Pixel / Conversions (third-party)
            "https://connect.facebook.net/en_US/fbevents.js",
            "https://pixel.facebook.com/tr?id=123",
            "https://an.facebook.com/v1/ad",
            "https://www.facebook.com/tr?id=123456&ev=PageView",
            "https://www.facebook.com/tr/?id=123456&ev=Lead",
            "https://www.facebook.com/privacy_sandbox/pixel/register/trigger/?id=123456",
            // Content recommendation & programmatic ads
            "https://cdn.taboola.com/libtrc/pub/loader.js",
            "https://widgets.outbrain.com/outbrain.js",
            "https://images.outbrainimg.com/transform/v3/eyJ.jpg",
            "https://static.criteo.net/js/ld/ld.js",
            "https://c.amazon-adsystem.com/aax2/apstag.js",
            "https://z-na.assoc-amazon.com/widgets/q",
            "https://advertising.amazon.com/pixel",
            // Social pixels (TikTok, LinkedIn, X/Twitter, Snapchat, Reddit, Pinterest, Bing)
            "https://analytics.tiktok.com/i18n/pixel/events.js",
            "https://analytics-sg.tiktok.com/api/v2/pixel",
            "https://business-api.tiktok.com/open_api/v1.3/pixel/track/",
            "https://snap.licdn.com/li.lms-analytics/insight.min.js",
            "https://px.ads.linkedin.com/collect/",
            "https://static.ads-twitter.com/uwt.js",
            "https://analytics.x.com/i/adsct",
            "https://ads.x.com/pixel",
            "https://tr.snapchat.com/p",
            "https://sc-static.net/scevent.min.js",
            "https://alb.reddit.com/rp.gif",
            "https://bat.bing.com/bat.js",
            "https://bat.bing.net/action/0",
            // Analytics, session replay, telemetry & attribution
            "https://static.hotjar.com/c/hotjar-123.js",
            "https://t.contentsquare.net/uxa/abc.js",
            "https://api-js.mixpanel.com/track/",
            "https://api2.amplitude.com/2/httpapi",
            "https://api.segment.io/v1/t",
            "https://cdn.segment.com/analytics.js/v1/key/analytics.min.js",
            "https://api.segment.com/v1/p",
            "https://o12345.ingest.sentry.io/api/1/envelope/",
            "https://o12345.ingest.us.sentry.io/api/1/envelope/",
            "https://o12345.ingest.de.sentry.io/api/1/envelope/",
            "https://www.clarity.ms/tag/abc",
            "https://mc.yandex.ru/metrika/tag.js",
            "https://mc.yandex.com/metrika/tag.js",
            "https://metrica.yandex.com/watch/12345",
            "https://an.yandex.ru/system/context.js",
            "https://sdk.iad-01.braze.com/api/v3/data/",
            "https://sdk.fra-01.braze.eu/api/v3/data/",
            "https://js.appboycdn.com/web-sdk/5.0/braze.min.js",
            "https://websdk.appsflyer.com/st",
            "https://wa.appsflyersdk.com/events",
            "https://r.lr-ingest.io/i",
            "https://static.cloudflareinsights.com/beacon.min.js",
            "https://collect.tealiumiq.com/event",
            "https://optimizely.com/script.js",
            "https://cdn.optimizely.com/js/12345.js",
            "https://edigitalsurvey.com/survey.js",
        ] {
            assert!(
                engine.should_block(&url(tracker_url), Some("news.example.com"), false),
                "expected tracker URL to be blocked: {tracker_url}"
            );
        }

        // Verify newly added BBC trackers on bbc.com specifically.
        for bbc_tracker in [
            "https://cdn.optimizely.com/js/999.js",
            "https://optimizely.com/api/v1/event",
            "https://edigitalsurvey.com/widget.js",
        ] {
            assert!(
                engine.should_block(&url(bbc_tracker), Some("www.bbc.com"), false),
                "expected tracker URL to be blocked on bbc.com: {bbc_tracker}"
            );
        }
    }

    #[test]
    fn host_block_counter_evicts_oldest_without_wiping_active_hosts() {
        let engine = AdblockEngine::new();
        let ad = url("https://doubleclick.net/ad.js");
        assert!(engine.should_block_and_record(&ad, Some("active-first.example"), false));
        for i in 0..MAX_TRACKED_HOSTS {
            let host = format!("site-{i}.example");
            assert!(engine.should_block_and_record(&ad, Some(&host), false));
        }
        // Keep `active-first.example` out of eviction by visiting it before overflow,
        // or check that recent hosts survive when a single new host pushes over MAX_TRACKED_HOSTS.
        let recent_host = format!("site-{}.example", MAX_TRACKED_HOSTS - 1);
        assert_eq!(engine.blocked_for_host(&recent_host), 1);
        assert_eq!(engine.blocked_for_host("site-0.example"), 1);
        assert_eq!(engine.blocked_for_host("active-first.example"), 0);
    }

    #[test]
    fn preserves_auth_login_media_turnstile_github_and_first_party_apps() {
        let engine = AdblockEngine::new();

        for safe_third_party_url in [
            // Google Sign-In, OAuth, Fonts, Maps, reCAPTCHA
            "https://accounts.google.com/gsi/client",
            "https://accounts.google.com/o/oauth2/v2/auth",
            "https://apis.google.com/js/platform.js",
            "https://fonts.googleapis.com/css2?family=Inter",
            "https://fonts.gstatic.com/s/inter/v18/font.woff2",
            "https://www.google.com/recaptcha/api.js",
            "https://maps.googleapis.com/maps/api/js",
            // YouTube video & embeds
            "https://www.youtube.com/iframe_api",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
            "https://r3---sn-abc123.googlevideo.com/videoplayback?id=1",
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg",
            // WhatsApp
            "https://web.whatsapp.com/app.js",
            "https://static.whatsapp.net/rsrc.php/v3/y.js",
            "https://media.whatsapp.net/v/t62",
            // Facebook Login SDK & OAuth (non-pixel paths)
            "https://connect.facebook.net/en_US/sdk.js",
            "https://www.facebook.com/v18.0/dialog/oauth",
            "https://www.facebook.com/x/oauth/status",
            "https://graph.facebook.com/v18.0/me",
            // Stripe & Cloudflare Turnstile / CDN
            "https://js.stripe.com/v3/",
            "https://checkout.stripe.com/c/pay/cs_test",
            "https://challenges.cloudflare.com/turnstile/v0/api.js",
            "https://cdnjs.cloudflare.com/ajax/libs/dompurify/3.0.0/purify.min.js",
            // GitHub auth, API & static assets
            "https://github.com/login/oauth/authorize",
            "https://api.github.com/repos/servo/servo",
            "https://github.githubassets.com/assets/app.js",
            "https://avatars.githubusercontent.com/u/1?v=4",
            // Sentry SDK & web UI CDNs (ingest stays blocked on sentry.io)
            "https://s1.sentry-cdn.com/_static/dist/sentry/app.js",
            "https://browser.sentry-cdn.com/8.0.0/bundle.min.js",
            "https://js.sentry-cdn.com/abc123.min.js",
            // Tealium iQ tag loader (collection stays blocked on tealiumiq.com)
            "https://tags.tiqcdn.com/utag/org/main/prod/utag.js",
            // Non-pixel Snapchat static asset
            "https://sc-static.net/assets/web-app.js",
        ] {
            assert!(
                !engine.should_block(&url(safe_third_party_url), Some("shop.example.com"), false),
                "essential auth/login/media/CDN URL must remain unblocked: {safe_third_party_url}"
            );
        }

        // First-party / sister-domain traffic stays unblocked on its own apps
        for (request, initiator) in [
            (
                "https://www.facebook.com/tr?id=123456&ev=PageView",
                "www.facebook.com",
            ),
            (
                "https://www.facebook.com/tr?id=123456&ev=PageView",
                "web.whatsapp.com",
            ),
            (
                "https://www.facebook.com/tr?id=123456&ev=PageView",
                "www.threads.net",
            ),
            ("https://sc-static.net/scevent.min.js", "www.snapchat.com"),
            (
                "https://o12345.ingest.sentry.io/api/1/envelope/",
                "myorg.sentry.io",
            ),
            (
                "https://sdk.iad-01.braze.com/api/v3/data/",
                "dashboard.braze.com",
            ),
            (
                "https://sdk.fra-01.braze.eu/api/v3/data/",
                "dashboard.braze.eu",
            ),
            (
                "https://js.appboycdn.com/web-sdk/5.0/braze.min.js",
                "dashboard.braze.com",
            ),
            (
                "https://js.appboycdn.com/web-sdk/5.0/braze.min.js",
                "dashboard.braze.eu",
            ),
        ] {
            assert!(
                !engine.should_block(&url(request), Some(initiator), false),
                "first-party / sister-domain request must remain unblocked: {request} on {initiator}"
            );
        }
    }
}
