/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod str0m_controller;

use servo_media_streams::registry::MediaStreamId;
use servo_media_webrtc::datachannel::{DataChannelId, DataChannelInit, DataChannelMessage};
use servo_media_webrtc::thread::InternalEvent;
use servo_media_webrtc::{
    BundlePolicy, IceCandidate, SdpType, SessionDescription, WebRtcController,
    WebRtcControllerBackend, WebRtcDataChannelResult, WebRtcError, WebRtcResult, WebRtcSignaller,
};

use str0m_controller::Str0mController;

/// The upstream no-op controller, kept verbatim as the fallback: with
/// the `media_rust_webrtc_enabled` pref off (the default) or on any
/// spike construction error, behavior is bit-for-bit what it was
/// before the str0m spike — empty SDPs, dropped description
/// callbacks, `Ok(0)` for every data channel.
struct StubWebRtcController {
    /// Signaller used to trigger callback functions at script thread.
    #[expect(dead_code)]
    signaller: Box<dyn WebRtcSignaller>,
    /// Controller containing an event loop that listen events from script thread.
    #[expect(dead_code)]
    controller: WebRtcController,
}

impl WebRtcControllerBackend for StubWebRtcController {
    fn configure(&mut self, _: &str, _: BundlePolicy) -> WebRtcResult {
        Ok(())
    }

    fn set_remote_description(
        &mut self,
        _: SessionDescription,
        _: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }

    fn set_local_description(
        &mut self,
        _: SessionDescription,
        _: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }

    fn add_ice_candidate(&mut self, _: IceCandidate) -> WebRtcResult {
        Ok(())
    }

    fn create_offer(
        &mut self,
        callback: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        // FIXME: Generate an SDP offer, instead of using a placeholder.
        let session_description = SessionDescription {
            type_: SdpType::Offer,
            sdp: String::new(),
        };

        callback(session_description);

        Ok(())
    }

    fn create_answer(
        &mut self,
        callback: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        // FIXME: Generate an SDP answer, instead of using a placeholder.
        let session_description = SessionDescription {
            type_: SdpType::Answer,
            sdp: String::new(),
        };

        callback(session_description);

        Ok(())
    }

    fn add_stream(&mut self, _: &MediaStreamId) -> WebRtcResult {
        Ok(())
    }

    fn create_data_channel(&mut self, _: &DataChannelInit) -> WebRtcDataChannelResult {
        Ok(0)
    }

    fn close_data_channel(&mut self, _: &DataChannelId) -> WebRtcResult {
        Ok(())
    }

    fn send_data_channel_message(
        &mut self,
        _: &DataChannelId,
        _: &DataChannelMessage,
    ) -> WebRtcResult {
        Ok(())
    }

    fn internal_event(&mut self, _: InternalEvent) -> WebRtcResult {
        Ok(())
    }

    fn quit(&mut self) {}
}

enum GenericInner {
    Stub(StubWebRtcController),
    Str0m(Str0mController),
}

impl GenericInner {
    fn as_backend_mut(&mut self) -> &mut dyn WebRtcControllerBackend {
        match self {
            GenericInner::Stub(controller) => controller,
            GenericInner::Str0m(controller) => controller,
        }
    }
}

pub struct GenericWebRtcController {
    inner: GenericInner,
}

impl WebRtcControllerBackend for GenericWebRtcController {
    fn configure(&mut self, stun_server: &str, policy: BundlePolicy) -> WebRtcResult {
        self.inner.as_backend_mut().configure(stun_server, policy)
    }

    fn set_remote_description(
        &mut self,
        description: SessionDescription,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.inner
            .as_backend_mut()
            .set_remote_description(description, callback)
    }

    fn set_local_description(
        &mut self,
        description: SessionDescription,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.inner
            .as_backend_mut()
            .set_local_description(description, callback)
    }

    fn add_ice_candidate(&mut self, candidate: IceCandidate) -> WebRtcResult {
        self.inner.as_backend_mut().add_ice_candidate(candidate)
    }

    fn create_offer(
        &mut self,
        callback: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        self.inner.as_backend_mut().create_offer(callback)
    }

    fn create_answer(
        &mut self,
        callback: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        self.inner.as_backend_mut().create_answer(callback)
    }

    fn add_stream(&mut self, stream: &MediaStreamId) -> WebRtcResult {
        self.inner.as_backend_mut().add_stream(stream)
    }

    fn create_data_channel(&mut self, init: &DataChannelInit) -> WebRtcDataChannelResult {
        self.inner.as_backend_mut().create_data_channel(init)
    }

    fn close_data_channel(&mut self, channel: &DataChannelId) -> WebRtcResult {
        self.inner.as_backend_mut().close_data_channel(channel)
    }

    fn send_data_channel_message(
        &mut self,
        channel: &DataChannelId,
        message: &DataChannelMessage,
    ) -> WebRtcResult {
        self.inner
            .as_backend_mut()
            .send_data_channel_message(channel, message)
    }

    fn internal_event(&mut self, event: InternalEvent) -> WebRtcResult {
        self.inner.as_backend_mut().internal_event(event)
    }

    fn quit(&mut self) {
        self.inner.as_backend_mut().quit()
    }
}

pub fn construct(
    signaller: Box<dyn WebRtcSignaller>,
    controller: WebRtcController,
) -> Result<GenericWebRtcController, WebRtcError> {
    // Fork (timpim): the str0m spike is opt-in and failure-proof —
    // any construction error hands the signaller/controller back and
    // builds the stub instead, so callers (`construct(..).expect(..)`
    // in the GStreamer backend) can never newly fail here.
    if servo_config::pref!(media_rust_webrtc_enabled) {
        match Str0mController::try_new(signaller, controller) {
            Ok(controller) => {
                return Ok(GenericWebRtcController {
                    inner: GenericInner::Str0m(controller),
                });
            },
            Err((error, signaller, controller)) => {
                log::warn!("webrtc spike: falling back to stub controller: {error:?}");
                return Ok(GenericWebRtcController {
                    inner: GenericInner::Stub(StubWebRtcController {
                        signaller,
                        controller,
                    }),
                });
            },
        }
    }
    Ok(GenericWebRtcController {
        inner: GenericInner::Stub(StubWebRtcController {
            signaller,
            controller,
        }),
    })
}
