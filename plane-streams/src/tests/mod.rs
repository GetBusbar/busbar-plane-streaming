//! Test-only wiring: the door table, the plane's pure helpers and the dialect fixtures.

/// What a request path matches: the doors the plane declares.
mod doors {
    use crate::door::{sideband_call_id, Door, GET, POST};
    use busbar_plugin_sdk::plane::{CALLER_HOLDER, CALLER_SIGNED, ROUTE_UPGRADE};

    /// Route ids count from 1 in declaration order, and round-trip through `of_route`.
    #[test]
    fn route_ids_count_from_one_and_round_trip() {
        for (at, door) in Door::ALL.into_iter().enumerate() {
            assert_eq!(door.route() as usize, at + 1);
            assert_eq!(Door::of_route(door.route()), Some(door));
        }
        assert_eq!(Door::of_route(0), None);
        assert_eq!(Door::of_route(7), None);
    }

    /// No two doors share a pattern, and none is a prefix route.
    #[test]
    fn no_two_doors_share_a_pattern() {
        for a in Door::ALL {
            for b in Door::ALL {
                assert!(a == b || a.pattern() != b.pattern(), "{a:?} {b:?}");
            }
        }
    }

    /// The four socket doors are upgrade routes with GET; the mint and the SDP offer are POSTs
    /// that are not; the telephony door admits a signed sender and every other door a credential
    /// holder (the SDP door's caller may present the ticket core issued).
    #[test]
    fn the_socket_doors_upgrade_and_only_the_telephony_door_admits_a_signed_sender() {
        for door in Door::ALL {
            let socket = !matches!(door, Door::Mint | Door::Sdp);
            assert_eq!(door.flags() == ROUTE_UPGRADE, socket, "{door:?}");
            assert_eq!(door.methods(), if socket { GET } else { POST }, "{door:?}");
            assert_eq!(door.is_session(), door != Door::Mint);
            assert_eq!(
                door.caller(),
                if door == Door::Twilio {
                    CALLER_SIGNED
                } else {
                    CALLER_HOLDER
                }
            );
        }
        assert_eq!(Door::Twilio.pattern(), "/twilio/{call_id}");
    }

    /// A sideband names busbar's call by its `{call_id}` segment, well formed or not at all.
    #[test]
    fn a_sideband_names_its_call_by_a_well_formed_segment() {
        assert_eq!(
            sideband_call_id("/v1/realtime/sideband/rtc_ab-12?x=1"),
            Some("rtc_ab-12")
        );
        assert_eq!(sideband_call_id("/v1/realtime/sideband/"), None);
        assert_eq!(sideband_call_id("/v1/realtime/sideband/a b"), None);
        assert_eq!(sideband_call_id("/v1/realtime/gemini/rtc_a"), None);
    }
}

/// Wire rendering of a downlink Twilio audio frame.
mod twilio_render_tests;

mod voice_twilio_fixtures;

/// The frames the plane writes, against the vendors' documents.
mod vendor_spec;

/// One Gemini usage report reads the same through the direct and the bridge door, a frame the
/// bridge's bounded reader refuses included.
mod gemini_usage_equal;

/// A Realtime member's function call too large for the bounded reader still opens its call.
mod openai_tool_open;

/// The website's promises of the plane (C41 the session lock, C55 the meter), each proven.
mod promised;

pub(crate) mod session_recording;

pub(crate) mod wirekit;

mod gate_frame_ownership;

/// The realtime output gate copies only frames it must retain.
mod hotpath_copies;

/// Single-pass JSON validation, `text_of` fast-path, `unique()`, and `Document::call` arena reuse.
mod spans_and_output_tests;

/// Zero production `serde_json::Value`/`Map` DOM paths and `OpenAiRealtimeCodec::meter_head_in` arena reuse.
mod zero_dom_and_arena_tests;
