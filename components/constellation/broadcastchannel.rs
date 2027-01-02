/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::hash_map::Entry;

use log::warn;
use rustc_hash::FxHashMap;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::BroadcastChannelRouterId;
use servo_constellation_traits::BroadcastChannelMsg;
use servo_url::ImmutableOrigin;

type ChannelKey = (ImmutableOrigin, bool);

#[derive(Default)]
pub(crate) struct BroadcastChannels {
    /// A map of broadcast routers to their Generic sender.
    routers: FxHashMap<BroadcastChannelRouterId, GenericCallback<BroadcastChannelMsg>>,

    /// A map of `(origin, is_private)` to a map of channel name to a list of relevant routers.
    channels: FxHashMap<ChannelKey, FxHashMap<String, Vec<BroadcastChannelRouterId>>>,

    /// Reverse index of `router_id -> ((origin, is_private), channel_names)` for O(channels)
    /// cleanup and pruning when a router is removed or dies.
    router_channels: FxHashMap<BroadcastChannelRouterId, (ChannelKey, Vec<String>)>,
}

impl BroadcastChannels {
    /// Add a new broadcast router.
    #[servo_tracing::instrument(skip_all)]
    pub fn new_broadcast_channel_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        broadcast_callback: GenericCallback<BroadcastChannelMsg>,
    ) {
        if self.routers.insert(router_id, broadcast_callback).is_some() {
            warn!("Multiple attempts to add BroadcastChannel router.");
        }
    }

    fn prune_channel_entry(
        &mut self,
        key: &ChannelKey,
        channel_name: &str,
        router_id: BroadcastChannelRouterId,
    ) {
        let remove_origin = if let Some(channels) = self.channels.get_mut(key) {
            let remove_channel = if let Some(routers) = channels.get_mut(channel_name) {
                routers.retain(|router| router != &router_id);
                routers.is_empty()
            } else {
                false
            };
            if remove_channel {
                channels.remove(channel_name);
            }
            channels.is_empty()
        } else {
            false
        };
        if remove_origin {
            self.channels.remove(key);
        }
    }

    /// Remove a broadcast router.
    #[servo_tracing::instrument(skip_all)]
    pub fn remove_broadcast_channel_router(&mut self, router_id: BroadcastChannelRouterId) {
        if self.routers.remove(&router_id).is_none() {
            warn!("Attempt to remove unknown BroadcastChannel router.");
        }
        // Remove the router from every channel it registered via the reverse index,
        // pruning empty router lists, inner maps, and outer `(origin, is_private)` entries.
        if let Some((key, channel_names)) = self.router_channels.remove(&router_id) {
            for channel_name in channel_names {
                self.prune_channel_entry(&key, &channel_name, router_id);
            }
        }
    }

    /// Note a new channel-name relevant to a given broadcast router.
    #[servo_tracing::instrument(skip_all)]
    pub fn new_broadcast_channel_name_in_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        channel_name: String,
        origin: ImmutableOrigin,
        is_private: bool,
    ) {
        let key = (origin, is_private);
        let channels = self.channels.entry(key.clone()).or_default();
        let routers = channels.entry(channel_name.clone()).or_default();
        routers.push(router_id);
        match self.router_channels.entry(router_id) {
            Entry::Occupied(mut entry) => {
                let (existing_key, names) = entry.get_mut();
                if *existing_key == key {
                    names.push(channel_name);
                } else {
                    warn!(
                        "BroadcastChannel router {:?} registered channel {:?} for unexpected origin {:?}",
                        router_id, channel_name, key.0
                    );
                }
            },
            Entry::Vacant(entry) => {
                entry.insert((key, vec![channel_name]));
            },
        }
    }

    /// Remove a channel-name for a given broadcast router.
    #[servo_tracing::instrument(skip_all)]
    pub fn remove_broadcast_channel_name_in_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        channel_name: String,
        origin: ImmutableOrigin,
        is_private: bool,
    ) {
        let key = (origin, is_private);
        let remove_origin = if let Some(channels) = self.channels.get_mut(&key) {
            let is_empty = if let Some(routers) = channels.get_mut(&channel_name) {
                routers.retain(|router| router != &router_id);
                routers.is_empty()
            } else {
                return warn!(
                    "Multiple attempts to remove name for BroadcastChannel {:?} at {:?}",
                    channel_name, key.0
                );
            };
            if is_empty {
                channels.remove(&channel_name);
            }
            channels.is_empty()
        } else {
            return warn!(
                "Attempt to remove a channel name for an origin without channels {:?}",
                key.0
            );
        };
        if remove_origin {
            self.channels.remove(&key);
        }
        if let Some((existing_key, names)) = self.router_channels.get_mut(&router_id) &&
            *existing_key == key
        {
            names.retain(|name| name != &channel_name);
            if names.is_empty() {
                self.router_channels.remove(&router_id);
            }
        }
    }

    /// Broadcast a message via routers in various event-loops.
    #[servo_tracing::instrument(skip_all)]
    pub fn schedule_broadcast(
        &mut self,
        router_id: BroadcastChannelRouterId,
        message: BroadcastChannelMsg,
        is_private: bool,
    ) {
        let key = (message.origin.clone(), is_private);
        let mut dead_routers = Vec::new();
        if let Some(channels) = self.channels.get(&key) {
            let routers = match channels.get(&message.channel_name) {
                Some(routers) => routers,
                None => return warn!("Broadcast to channel name without active routers."),
            };
            // Exclude the sender of the broadcast; broadcasting locally happens at send time.
            let Some(last_idx) = routers.iter().rposition(|router| router != &router_id) else {
                return;
            };
            for router in &routers[..last_idx] {
                if router == &router_id {
                    continue;
                }
                if let Some(broadcast_ipc_sender) = self.routers.get(router) {
                    if broadcast_ipc_sender.send(message.clone()).is_err() {
                        warn!("Failed to broadcast message to router: {:?}", router);
                        if !dead_routers.contains(router) {
                            dead_routers.push(*router);
                        }
                    }
                } else {
                    warn!("No sender for broadcast router: {:?}", router);
                    if !dead_routers.contains(router) {
                        dead_routers.push(*router);
                    }
                }
            }
            let last_router = routers[last_idx];
            if let Some(broadcast_ipc_sender) = self.routers.get(&last_router) {
                if broadcast_ipc_sender.send(message).is_err() {
                    warn!("Failed to broadcast message to router: {:?}", last_router);
                    if !dead_routers.contains(&last_router) {
                        dead_routers.push(last_router);
                    }
                }
            } else {
                warn!("No sender for broadcast router: {:?}", last_router);
                if !dead_routers.contains(&last_router) {
                    dead_routers.push(last_router);
                }
            }
        } else {
            warn!(
                "Attempt to schedule a broadcast for an origin without routers {:?}",
                message.origin
            );
        }
        for dead_router in dead_routers {
            self.remove_broadcast_channel_router(dead_router);
        }
    }
}
