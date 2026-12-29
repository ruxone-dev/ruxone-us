// SPDX-License-Identifier: GPL-2.0-or-later
//! Accessories plugged into a controller (headset, Chatpad). Each has its
//! own GIP client ID behind the controller's radio link and shares the
//! controller's data sequence, as in xone (`bus/bus.c`, `bus/protocol.c`).
//!
//! announce -> IDENTIFY request; identify reply -> attached, with its device
//! class; STATUS without the connected flag -> detached. Headsets (`headset`)
//! and Chatpads (`chatpad`) are started; an accessory no class driver handles stays unpowered: only its
//! packets are acknowledged.

use std::time::{Duration, Instant};

use ruxone_controller::{DeviceClass, DeviceId};
use ruxone_protocol::{Ack, ChunkReceiver, Packet, ReceiveEvent, command as gip_command};

use super::chatpad::Chatpad;
use super::{
    GIP_CHUNK_CAPACITY, GipClient, GipOut, announced, device_id, encode_identify, gip_name,
    gip_option, just_asked, single_ack,
};

pub(super) struct Accessory {
    device: Option<DeviceId>,
    /// Known once the identify reply arrived: the accessory is attached.
    class: Option<DeviceClass>,
    chunks: Box<ChunkReceiver<GIP_CHUNK_CAPACITY>>,
    /// The identify transfer moved since the last announce; as for the
    /// controller, an announce without that means it stalled.
    chunk_since_announce: bool,
    chunk_progress: u16,
    /// When the last identify request was made.
    pub(super) asked: Option<Instant>,
    pub(super) chatpad: Option<Chatpad>,
}

impl Accessory {
    fn new(client: u8, device: Option<DeviceId>) -> Result<Self, String> {
        Ok(Self {
            device,
            class: None,
            chunks: Box::new(
                ChunkReceiver::new(client).map_err(|e| format!("chunk receiver: {e:?}"))?,
            ),
            chunk_since_announce: false,
            chunk_progress: 0,
            asked: None,
            chatpad: None,
        })
    }

    pub(super) fn device(&self) -> Option<DeviceId> {
        self.device
    }

    pub(super) fn is_headset(&self) -> bool {
        self.class == Some(DeviceClass::Headset)
    }

    /// [`ChunkReceiver::again`]
    pub(super) fn repeat_ack(&mut self, clock: Duration) -> Option<Ack> {
        self.chunks.again(clock)
    }

    /// One chunk: a packet to send back, or a completed message.
    fn chunk(
        &mut self,
        packet: Packet<'_>,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<Option<Vec<u8>>, String> {
        let client = packet.header.client_id();
        match self.chunks.accept(packet) {
            Ok(ReceiveEvent::Acknowledge(ack)) => {
                if ack.length != self.chunk_progress {
                    self.chunk_progress = ack.length;
                    self.chunk_since_announce = true;
                }
                let mut out = [0u8; 32];
                let n = ack.encode(&mut out).map_err(|e| format!("ack: {e:?}"))?;
                outgoing.push(GipOut::Packet(out[..n].to_vec()));
                Ok(None)
            }
            Ok(ReceiveEvent::Complete(data)) => Ok(Some(data.to_vec())),
            Ok(ReceiveEvent::Pending) => {
                self.chunk_since_announce |= !self.chunks.is_behind();
                Ok(None)
            }
            Err(e) => {
                actions.push(format!("client {client} chunk error {e:?}"));
                Ok(None)
            }
        }
    }
}

impl GipClient {
    /// One packet from an accessory's GIP client.
    pub(super) fn accessory_packet(
        &mut self,
        packet: Packet<'_>,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        let h = packet.header;
        let client = h.client_id();
        let chunked = h.options & gip_option::CHUNK != 0;
        let internal = h.options & gip_option::INTERNAL != 0;
        if !chunked && h.options & gip_option::ACKNOWLEDGE != 0 {
            let mut out = [0u8; 32];
            outgoing.push(GipOut::Packet(single_ack(h, &mut out)?));
        }
        if !chunked && internal && h.command == gip_command::ANNOUNCE {
            return self.accessory_announce(client, packet.payload, outgoing, actions);
        }
        let second = self.has_chatpad();
        let without_place = self.headset_without_place(client);
        // Only an announce makes an accessory known.
        let Some(accessory) = self.accessories.get_mut(&client) else {
            actions.push(format!("client {client} {} ignored", gip_name(h.command)));
            return Ok(());
        };
        let complete;
        let data = if chunked {
            let Some(message) = accessory.chunk(packet, outgoing, actions)? else {
                return Ok(());
            };
            complete = message;
            &complete[..]
        } else {
            packet.payload
        };
        match h.command {
            gip_command::IDENTIFY if internal && accessory.class.is_none() => {
                // Without a readable class nothing can drive it.
                let class = DeviceClass::from_identify(data)
                    .unwrap_or_else(|e| {
                        actions.push(format!("client {client} identify classes {e:?}"));
                        None
                    })
                    .unwrap_or(DeviceClass::Other);
                accessory.class = Some(class);
                if class == DeviceClass::Chatpad {
                    if second {
                        actions.push(format!("client {client} not used: a second Chatpad"));
                    } else {
                        accessory.chatpad = Chatpad::new(data);
                        if accessory.chatpad.is_none() {
                            actions.push(format!("client {client} no HID descriptor"));
                        }
                    }
                }
                actions.push(format!("client {client} attached: {class:?}"));
                let device = accessory.device;
                outgoing.push(GipOut::AccessoryAttached {
                    client,
                    class,
                    device,
                });
                if class == DeviceClass::Headset {
                    self.headset_start(client, device, data, outgoing, actions)?;
                }
            }
            gip_command::IDENTIFY if internal && without_place => {
                let device = accessory.device;
                self.headset_start(client, device, data, outgoing, actions)?;
            }
            gip_command::STATUS
                if internal && ruxone_protocol::status_connected(data) == Some(false) =>
            {
                self.accessory_detach(client, outgoing, actions);
            }
            command
                if internal
                    && self.headset_message(client, command, data, outgoing, actions)? => {}
            command
                if internal && self.chatpad_message(client, command, data, outgoing, actions) => {}
            _ => actions.push(format!("client {client} {} ignored", gip_name(h.command))),
        }
        Ok(())
    }

    fn accessory_announce(
        &mut self,
        client: u8,
        payload: &[u8],
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) -> Result<(), String> {
        let device = announced(payload, actions).map(|a| device_id(&a));
        if self
            .accessories
            .get(&client)
            .is_some_and(|a| a.device == device && just_asked(a.asked))
        {
            actions.push(format!(
                "client {client} announce right after the identify request ignored"
            ));
            return Ok(());
        }
        if let Some(accessory) = self.accessories.get_mut(&client)
            && accessory.class.is_none()
            && accessory.chunks.is_active()
            && accessory.chunk_since_announce
        {
            accessory.chunk_since_announce = false;
            actions.push(format!("client {client} announce during identify transfer"));
            return Ok(());
        }
        // The same one announced again after it was attached stays attached
        // and is only asked again, as in xone (which ignores the reply; here it
        // starts a headset that has no place).
        // Otherwise it is new, replaced, or its identify reply was lost.
        let same = self
            .accessories
            .get(&client)
            .is_some_and(|a| a.class.is_some() && a.device == device);
        if same {
            self.chatpad_stop(client, outgoing, actions);
        } else {
            self.accessory_detach(client, outgoing, actions);
            self.accessories
                .insert(client, Accessory::new(client, device)?);
        }
        let sequence = self.next_sequence();
        outgoing.push(encode_identify(client, sequence)?);
        if let Some(accessory) = self.accessories.get_mut(&client) {
            accessory.asked = Some(Instant::now());
        }
        actions.push(format!("client {client} identify requested"));
        Ok(())
    }

    /// Forget one accessory; `AccessoryDetached` only if it was attached.
    fn accessory_detach(
        &mut self,
        client: u8,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) {
        self.headsets.remove(&client);
        if let Some(accessory) = self.accessories.remove(&client)
            && accessory.class.is_some()
        {
            outgoing.push(GipOut::AccessoryDetached { client });
            actions.push(format!("client {client} detached"));
        }
    }

    /// The controller restarted its session: its accessories announce anew.
    pub(super) fn detach_accessories(
        &mut self,
        outgoing: &mut Vec<GipOut>,
        actions: &mut Vec<String>,
    ) {
        let clients: Vec<u8> = self.accessories.keys().copied().collect();
        for client in clients {
            self.accessory_detach(client, outgoing, actions);
        }
    }
}
