use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use body_telegram::{
    APPROVAL_CALLBACK_PREFIX, BlobResolver, DEFAULT_BODY_ID, LiveTelegramTransport, MediaSource,
    MemoryBlobStager, OutboundTelegramEvent, PollKind, RecordedCall, RecordingTelegramTransport,
    SendPollPayload, TELEGRAM_TEXT_CAP, TelegramBody, TelegramPluginConfig, TelegramTransport,
    TgAnimation, TgCallbackQuery, TgChat, TgChatAction, TgChatMember, TgChatMemberUpdated,
    TgContact, TgDocument, TgLocation, TgMessage, TgMessageReactionCountUpdated,
    TgMessageReactionUpdated, TgPhotoSize, TgPoll, TgPollAnswer, TgPollOption, TgReactionCount,
    TgReactionType, TgSticker, TgUpdate, TgUser, TgVenue, TgVideo, TgVoice, extract_receipt_pids,
};
use monoharness_body_kit::PersistentBodyRuntime;
use monoharness_body_sdk::{
    ActionExecuteParams, ActionId, ActorId, Audience, BodyDiscoverParams, BodyHandler, BodyId,
    CapabilityId, HAct, MAX_INLINE_ATTACHMENT_BYTES, OpaquePayload, PerceptEmitParams, PlaceId,
    ReceiptOutcome, Waist2ErrorCode, Waist2Headers, Waist2Method, Waist2Request, Waist2Response,
    sort_capabilities,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct MapBlobResolver(HashMap<String, Vec<u8>>);

impl BlobResolver for MapBlobResolver {
    fn fetch_blob(&self, blob_ref: &str) -> Result<Vec<u8>, String> {
        self.0
            .get(blob_ref)
            .cloned()
            .ok_or_else(|| format!("missing blob '{blob_ref}'"))
    }
}

fn make_exec(action_id: &str, cap: &str, place: &str, payload: Vec<u8>) -> ActionExecuteParams {
    ActionExecuteParams {
        headers: Waist2Headers::new(format!("idem-{action_id}")),
        action_id: ActionId::new(action_id),
        capability_id: CapabilityId::new(cap),
        places: vec![PlaceId::new(place)],
        audience: Audience::new([ActorId::new("tg:user:42")]),
        payload: OpaquePayload::from_bytes(payload),
        timeout_ms: Some(5_000),
        h_act: None,
    }
}

#[test]
fn discover_lists_sorted_native_capabilities_with_hashes() {
    let mut body = TelegramBody::new(
        BodyId::new("body-telegram"),
        RecordingTelegramTransport::default(),
    );
    let res = body
        .discover(BodyDiscoverParams {
            headers: Waist2Headers::new("d1"),
            body_id: None,
        })
        .expect("discover succeeds");

    let ids: Vec<&str> = res.capabilities.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "approval.prompt",
            "chat.delete",
            "chat.edit",
            "chat.react",
            "chat.send_buttons",
            "chat.send_media",
            "chat.send_poll",
            "chat.send_sticker",
            "chat.speak",
            "chat.typing",
        ]
    );

    let mut expected_sorted = res.capabilities.clone();
    sort_capabilities(&mut expected_sorted);
    assert_eq!(res.capabilities, expected_sorted);
    assert!(
        res.capabilities
            .iter()
            .all(|c| c.capability_schema_hash.as_str().starts_with("sha256:"))
    );
}

#[test]
fn chat_speak_split_bubble_typing_buttons_and_echo_registration() {
    let mut body = TelegramBody::new(
        BodyId::new("body-telegram"),
        RecordingTelegramTransport::default(),
    );

    let long_text = format!("{} {}", "A".repeat(3000), "B".repeat(2000));
    assert!(long_text.len() > TELEGRAM_TEXT_CAP);

    let payload = json!({
        "text": long_text,
        "parse_mode": "HTML",
        "reply_to_message_id": 55,
        "buttons": [[{ "text": "Details", "callback_data": "details:1" }]]
    });

    let res = body
        .execute(make_exec(
            "act-speak-1",
            "chat.speak",
            "tg:group:-100123:topic:77",
            payload.to_string().into_bytes(),
        ))
        .expect("execute succeeds");

    assert!(res.accepted);
    let receipt = res.receipt.expect("receipt present");
    assert_eq!(receipt.outcome, ReceiptOutcome::Done);
    assert_eq!(receipt.delivered_units, Some(2));
    let pids = extract_receipt_pids(&receipt);
    assert_eq!(pids.len(), 2);
    assert!(body.echo_registry(-100123).unwrap().is_self_echo(&pids[0]));
    assert!(body.echo_registry(-100123).unwrap().is_self_echo(&pids[1]));

    let calls = body.transport().snapshot_calls();
    assert!(matches!(
        calls[0],
        RecordedCall::SendChatAction {
            chat_id: -100123,
            thread_id: Some(77),
            action: TgChatAction::Typing
        }
    ));
    match &calls[1] {
        RecordedCall::SendMessage {
            chat_id,
            thread_id,
            parse_mode,
            reply_to_message_id,
            buttons,
            ..
        } => {
            assert_eq!(*chat_id, -100123);
            assert_eq!(*thread_id, Some(77));
            assert_eq!(parse_mode.as_deref(), Some("HTML"));
            assert_eq!(*reply_to_message_id, Some(55));
            assert!(
                buttons.is_none(),
                "buttons should attach only to final bubble"
            );
        }
        other => panic!("expected SendMessage, got {other:?}"),
    }
    match &calls[2] {
        RecordedCall::SendMessage {
            reply_to_message_id,
            buttons,
            ..
        } => {
            assert!(reply_to_message_id.is_none());
            assert!(buttons.is_some(), "final bubble carries inline buttons");
        }
        other => panic!("expected SendMessage, got {other:?}"),
    }
}

#[test]
fn chat_send_buttons_react_typing_edit_delete_poll_sticker() {
    let mut resolver_map = HashMap::new();
    resolver_map.insert(
        "blob://sha256/sticker123".to_owned(),
        b"WEBP_BYTES".to_vec(),
    );
    let mut body = TelegramBody::new(
        BodyId::new("body-telegram"),
        RecordingTelegramTransport::default(),
    )
    .with_blob_resolver(Arc::new(MapBlobResolver(resolver_map)));

    // 1. chat.send_buttons
    let btn_res = body
        .execute(make_exec(
            "act-btn",
            "chat.send_buttons",
            "tg:dm:42",
            json!({
                "text": "Choose:",
                "buttons": [[
                    { "text": "Approve", "callback_data": "approve:1" },
                    { "text": "Docs", "url": "https://example.org" }
                ]],
                "reply_to_message_id": 10
            })
            .to_string()
            .into_bytes(),
        ))
        .unwrap();
    assert_eq!(btn_res.receipt.unwrap().outcome, ReceiptOutcome::Done);

    // 2. chat.react (set + clear)
    let react_set = body
        .execute(make_exec(
            "act-react-1",
            "chat.react",
            "tg:dm:42",
            json!({ "message_id": 10, "emoji": "🔥", "is_big": true })
                .to_string()
                .into_bytes(),
        ))
        .unwrap();
    assert_eq!(react_set.receipt.unwrap().outcome, ReceiptOutcome::Done);

    let react_clear = body
        .execute(make_exec(
            "act-react-2",
            "chat.react",
            "tg:dm:42",
            json!({ "message_id": 10, "emoji": "" })
                .to_string()
                .into_bytes(),
        ))
        .unwrap();
    assert_eq!(react_clear.receipt.unwrap().outcome, ReceiptOutcome::Done);

    // 3. chat.typing
    let typing = body
        .execute(make_exec(
            "act-typing",
            "chat.typing",
            "tg:dm:42",
            json!({ "action": "record_voice" }).to_string().into_bytes(),
        ))
        .unwrap();
    assert_eq!(typing.receipt.unwrap().outcome, ReceiptOutcome::Done);

    // 4. chat.send_sticker via blob_ref
    let sticker = body
        .execute(make_exec(
            "act-sticker",
            "chat.send_sticker",
            "tg:dm:42",
            json!({ "blob_ref": "blob://sha256/sticker123", "emoji": "😎" })
                .to_string()
                .into_bytes(),
        ))
        .unwrap();
    assert_eq!(sticker.receipt.unwrap().outcome, ReceiptOutcome::Done);

    // 5. chat.send_poll (quiz)
    let poll = body
        .execute(make_exec(
            "act-poll",
            "chat.send_poll",
            "tg:group:-500",
            json!({
                "question": "2+2?",
                "options": ["3", "4", "5"],
                "kind": "quiz",
                "correct_option_id": 1,
                "is_anonymous": false
            })
            .to_string()
            .into_bytes(),
        ))
        .unwrap();
    assert_eq!(poll.receipt.unwrap().outcome, ReceiptOutcome::Done);

    // 6. chat.edit
    let edit = body
        .execute(make_exec(
            "act-edit",
            "chat.edit",
            "tg:dm:42",
            json!({
                "message_id": 1001,
                "text": "Updated!",
                "parse_mode": "MarkdownV2"
            })
            .to_string()
            .into_bytes(),
        ))
        .unwrap();
    assert_eq!(edit.receipt.unwrap().outcome, ReceiptOutcome::Done);

    // 7. chat.delete
    let del = body
        .execute(make_exec(
            "act-del",
            "chat.delete",
            "tg:dm:42",
            json!({ "message_id": 1001 }).to_string().into_bytes(),
        ))
        .unwrap();
    assert_eq!(del.receipt.unwrap().outcome, ReceiptOutcome::Done);

    let calls = body.transport().snapshot_calls();
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedCall::SetMessageReaction {
            message_id: 10,
            emoji: Some(e),
            is_big: true,
            ..
        } if e == "🔥"
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedCall::SetMessageReaction {
            message_id: 10,
            emoji: None,
            ..
        }
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedCall::SendChatAction {
            action: TgChatAction::RecordVoice,
            ..
        }
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedCall::SendSticker {
            source: MediaSource::Bytes { data, .. },
            emoji: Some(em),
            ..
        } if data == b"WEBP_BYTES" && em == "😎"
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedCall::SendPoll {
            chat_id: -500,
            poll: SendPollPayload {
                kind: PollKind::Quiz,
                correct_option_id: Some(1),
                ..
            },
            ..
        }
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedCall::EditMessageText {
            message_id: 1001,
            text,
            ..
        } if text == "Updated!"
    )));
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedCall::DeleteMessage {
            chat_id: 42,
            message_id: 1001,
        }
    )));
}

#[test]
fn chat_send_media_single_and_multi_media_group() {
    let mut resolver_map = HashMap::new();
    resolver_map.insert("blob://sha256/pic1".to_owned(), b"PNGDATA".to_vec());

    let mut body = TelegramBody::new(
        BodyId::new("body-telegram"),
        RecordingTelegramTransport::default(),
    )
    .with_blob_resolver(Arc::new(MapBlobResolver(resolver_map)));

    // Single voice note -> send_single_media
    let single = body
        .execute(make_exec(
            "act-media-1",
            "chat.send_media",
            "tg:dm:42",
            json!({
                "attachments": [{
                    "kind": "voice",
                    "bytes_base64": BASE64_STANDARD.encode(b"OGGVOICE"),
                    "filename": "note.ogg"
                }]
            })
            .to_string()
            .into_bytes(),
        ))
        .unwrap();
    let r1 = single.receipt.unwrap();
    assert_eq!(r1.outcome, ReceiptOutcome::Done);
    assert_eq!(r1.delivered_units, Some(1));

    // Multi-attachment (3 items) -> send_media_group
    let album = body
        .execute(make_exec(
            "act-media-group",
            "chat.send_media",
            "tg:group:-777",
            json!({
                "caption": "Album caption",
                "attachments": [
                    { "kind": "photo", "blob_ref": "blob://sha256/pic1" },
                    { "kind": "photo", "url": "https://example.org/p2.jpg" },
                    { "kind": "video", "file_id": "VID_FILE_ID_3" }
                ]
            })
            .to_string()
            .into_bytes(),
        ))
        .unwrap();
    let r2 = album.receipt.unwrap();
    assert_eq!(r2.outcome, ReceiptOutcome::Done);
    assert_eq!(r2.delivered_units, Some(3));
    let detail: Value = serde_json::from_str(r2.detail.as_deref().unwrap()).unwrap();
    assert_eq!(detail["media_group"], json!(true));
    assert_eq!(extract_receipt_pids(&r2).len(), 3);

    let calls = body.transport().snapshot_calls();
    assert!(
        calls
            .iter()
            .any(|c| matches!(c, RecordedCall::SendSingleMedia { .. }))
    );
    assert!(calls.iter().any(|c| matches!(
        c,
        RecordedCall::SendMediaGroup {
            chat_id: -777,
            items,
            ..
        } if items.len() == 3 && items[0].caption.as_deref() == Some("Album caption")
    )));
}

#[test]
fn errors_unknown_capability_empty_audience_and_unowned_place() {
    let mut body = TelegramBody::new(
        BodyId::new("body-telegram"),
        RecordingTelegramTransport::default(),
    );

    // -32001 unknown capability
    let err = body
        .execute(make_exec(
            "a1",
            "chat.nonexistent",
            "tg:dm:42",
            b"{}".to_vec(),
        ))
        .unwrap_err();
    assert_eq!(err.code, Waist2ErrorCode::UnknownCapability.code());

    // -32006 empty audience
    let mut empty_aud = make_exec("a2", "chat.speak", "tg:dm:42", b"hi".to_vec());
    empty_aud.audience = Audience::default();
    let err_aud = body.execute(empty_aud).unwrap_err();
    assert_eq!(err_aud.code, Waist2ErrorCode::UndeclaredAudience.code());

    // Unowned place -> Refused receipt
    let refused = body
        .execute(make_exec("a3", "chat.speak", "wa:dm:12345", b"hi".to_vec()))
        .unwrap();
    assert!(!refused.accepted);
    assert_eq!(refused.receipt.unwrap().outcome, ReceiptOutcome::Refused);

    // on_percept rejects empty audience & foreign place
    let foreign_percept = PerceptEmitParams {
        headers: Waist2Headers::new("p1"),
        actor: ActorId::new("tg:user:1"),
        origin_actor: None,
        place: PlaceId::new("cli:terminal"),
        audience: Some(Audience::new([ActorId::new("tg:user:1")])),
        timestamp_ms: monoharness_body_sdk::Time::from_millis(100),
        payload: OpaquePayload::from_bytes(b"hi".to_vec()),
        taint: monoharness_body_sdk::Taint::Untrusted,
        addressees: Vec::new(),
        named: Vec::new(),
        orient: Vec::new(),
        reply_to: None,
        correlation_id: None,
        channel: None,
        delta_obs: None,
        channel_prediction: None,
        length: None,
        negative_flag: None,
        repair: None,
        continued_attention: None,
        f_modal: None,
        embeddings: Vec::new(),
        attachments: Vec::new(),
        dialogue_act_gap: None,
        peer_expertise_margin: None,
    };
    assert!(body.on_percept(foreign_percept).is_err());
}

/// Every supergroup numbers its messages itself, so a person's message there can have the number
/// of one that the bot sent in another chat.
#[test]
fn a_message_is_heard_though_the_bot_sent_one_with_its_number_elsewhere() {
    let transport = RecordingTelegramTransport::new(777_000, "mono_tg_bot");
    let mut body = TelegramBody::new(BodyId::new("body-telegram"), transport)
        .with_boot_timestamp_ms(1_700_000_000_000);
    body.init_bot_identity().unwrap();
    let speak = make_exec("act-1", "chat.speak", "tg:dm:42", b"Hello".to_vec());
    let sent = body.execute(speak).unwrap().receipt.unwrap();
    let number: i64 = extract_receipt_pids(&sent)[0].parse().unwrap();

    let written_in = |chat_id: i64| -> TgUpdate {
        serde_json::from_value(json!({
            "update_id": 1,
            "message": {
                "message_id": number,
                "from": { "id": 88, "is_bot": false, "first_name": "Budi" },
                "date": 1_700_000_000,
                "chat": { "id": chat_id, "type": "supergroup", "title": "Shop" },
                "text": "@mono_tg_bot how much is it?"
            }
        }))
        .unwrap()
    };
    let heard = body.translate_update(&written_in(-100_999), None).unwrap();
    assert!(heard.is_some(), "a question in the group is dropped");
    // In the chat it was sent to, the number still means the bot's own message.
    assert!(
        body.translate_update(&written_in(42), None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn inbound_updates_translate_text_sticker_media_callback_reaction_and_echo_filter() {
    let mut transport = RecordingTelegramTransport::new(777_000, "mono_tg_bot");
    transport
        .files
        .insert("small_photo".to_owned(), b"JPEG_SMALL".to_vec());
    transport.files.insert(
        "big_doc".to_owned(),
        vec![0xAB; MAX_INLINE_ATTACHMENT_BYTES + 1024],
    );
    transport.admins.insert(
        -100999,
        vec![TgChatMember {
            status: "administrator".to_owned(),
            user: TgUser {
                id: 88,
                is_bot: false,
                first_name: "AdminAlice".to_owned(),
                last_name: None,
                username: Some("alice".to_owned()),
            },
        }],
    );

    let mut body = TelegramBody::new(BodyId::new("body-telegram"), transport)
        .with_boot_timestamp_ms(1_700_000_000_000);
    body.init_bot_identity().unwrap();
    let mut stager = MemoryBlobStager::default();

    // Send a message so EchoRegistry knows message_id 1001 came from act-bot-1
    let sent = body
        .execute(make_exec(
            "act-bot-1",
            "chat.send_buttons",
            "tg:group:-100999:topic:12",
            json!({
                "text": "Tap me",
                "buttons": [[{ "text": "Go", "callback_data": "go:42" }]]
            })
            .to_string()
            .into_bytes(),
        ))
        .unwrap();
    let bot_msg_id: i64 = extract_receipt_pids(&sent.receipt.unwrap())[0]
        .parse()
        .unwrap();

    // 1. Self-echo from bot's own user_id -> suppressed
    let self_upd = TgUpdate {
        update_id: 1,
        message: Some(TgMessage {
            message_id: 5000,
            message_thread_id: None,
            from: Some(TgUser {
                id: 777_000,
                is_bot: true,
                first_name: "TestBot".to_owned(),
                last_name: None,
                username: Some("mono_tg_bot".to_owned()),
            }),
            sender_chat: None,
            date: 1_700_000_000,
            chat: TgChat {
                id: 42,
                chat_type: "private".to_owned(),
                title: None,
                username: None,
                is_forum: None,
            },
            reply_to_message: None,
            edit_date: None,
            media_group_id: None,
            text: Some("echo".to_owned()),
            caption: None,
            photo: None,
            document: None,
            video: None,
            audio: None,
            voice: None,
            sticker: None,
            animation: None,
            location: None,
            venue: None,
            contact: None,
            poll: None,
            new_chat_members: None,
            left_chat_member: None,
        }),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    assert!(
        body.translate_update(&self_upd, Some(&mut stager))
            .unwrap()
            .is_none()
    );

    // 2. Group forum topic message with big document (>256 KiB -> blob/put) + @mention
    let rich_upd = TgUpdate {
        update_id: 2,
        message: Some(TgMessage {
            message_id: 2002,
            message_thread_id: Some(12),
            from: Some(TgUser {
                id: 42,
                is_bot: false,
                first_name: "Bob".to_owned(),
                last_name: None,
                username: Some("bob".to_owned()),
            }),
            sender_chat: None,
            date: 1_700_000_010,
            chat: TgChat {
                id: -100999,
                chat_type: "supergroup".to_owned(),
                title: Some("Devs".to_owned()),
                username: None,
                is_forum: Some(true),
            },
            reply_to_message: None,
            edit_date: None,
            media_group_id: Some("mg-99".to_owned()),
            text: Some("Hey @mono_tg_bot look".to_owned()),
            caption: Some("Hey @mono_tg_bot look".to_owned()),
            photo: None,
            document: Some(TgDocument {
                file_id: "big_doc".to_owned(),
                file_unique_id: "u2".to_owned(),
                file_name: Some("large.bin".to_owned()),
                mime_type: Some("application/octet-stream".to_owned()),
                file_size: Some((MAX_INLINE_ATTACHMENT_BYTES + 1024) as u64),
            }),
            video: None,
            audio: None,
            voice: None,
            sticker: None,
            animation: None,
            location: None,
            venue: None,
            contact: None,
            poll: None,
            new_chat_members: None,
            left_chat_member: None,
        }),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let percept = body
        .translate_update(&rich_upd, Some(&mut stager))
        .unwrap()
        .expect("percept emitted");
    assert_eq!(percept.place.as_str(), "tg:group:-100999:topic:12");
    assert_eq!(percept.actor.as_str(), "tg:user:42");
    let aud = percept.audience.as_ref().unwrap();
    assert!(aud.members.contains(&ActorId::new("tg:user:42")));
    assert!(aud.members.contains(&ActorId::new("tg:user:88")));
    // The agent is `soul` in every audience, never the bot's own platform account.
    assert!(aud.members.contains(&ActorId::new("soul")));
    assert!(!aud.members.contains(&ActorId::new("tg:bot:777000")));
    assert!(!percept.addressees.is_empty());
    assert_eq!(stager.staged.len(), 1);
    assert_eq!(percept.attachments.len(), 1);
    assert!(
        percept.attachments[0]
            .handle_id
            .starts_with("blob://staged/")
    );
    let payload_json: Value = serde_json::from_slice(percept.payload.as_bytes()).unwrap();
    assert_eq!(payload_json["type"], json!("media"));
    assert_eq!(payload_json["kind"], json!("document"));
    assert_eq!(payload_json["chat_kind"], json!("group"));
    assert_eq!(payload_json["chat_title"], json!("Devs"));
    assert_eq!(payload_json["sender_name"], json!("Bob"));
    assert_eq!(payload_json["filename"], json!("large.bin"));
    assert_eq!(payload_json["media"]["custody"], json!("blob_ref"));

    // 3. callback_query auto-answers and correlates back to act-bot-1
    let cb_upd = TgUpdate {
        update_id: 3,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: Some(TgCallbackQuery {
            id: "cbq-77".to_owned(),
            from: TgUser {
                id: 42,
                is_bot: false,
                first_name: "Bob".to_owned(),
                last_name: None,
                username: None,
            },
            message: Some(TgMessage {
                message_id: bot_msg_id,
                message_thread_id: Some(12),
                from: None,
                sender_chat: None,
                date: 1_700_000_020,
                chat: TgChat {
                    id: -100999,
                    chat_type: "supergroup".to_owned(),
                    title: None,
                    username: None,
                    is_forum: Some(true),
                },
                reply_to_message: None,
                edit_date: None,
                media_group_id: None,
                text: None,
                caption: None,
                photo: None,
                document: None,
                video: None,
                audio: None,
                voice: None,
                sticker: None,
                animation: None,
                location: None,
                venue: None,
                contact: None,
                poll: None,
                new_chat_members: None,
                left_chat_member: None,
            }),
            inline_message_id: None,
            chat_instance: Some("inst-1".to_owned()),
            data: Some("go:42".to_owned()),
        }),
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let cb_percept = body
        .translate_update(&cb_upd, None)
        .unwrap()
        .expect("callback percept");
    assert_eq!(
        cb_percept.correlation_id.as_ref().map(|c| c.as_str()),
        Some("act-bot-1")
    );
    let cb_json: Value = serde_json::from_slice(cb_percept.payload.as_bytes()).unwrap();
    assert_eq!(cb_json["callback_data"], json!("go:42"));
    assert!(body.transport().snapshot_calls().iter().any(|c| matches!(
        c,
        RecordedCall::AnswerCallbackQuery {
            callback_query_id,
            ..
        } if callback_query_id == "cbq-77"
    )));

    // 4. message_reaction
    let react_upd = TgUpdate {
        update_id: 4,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: Some(TgMessageReactionUpdated {
            chat: TgChat {
                id: 42,
                chat_type: "private".to_owned(),
                title: None,
                username: None,
                is_forum: None,
            },
            message_id: bot_msg_id,
            user: Some(TgUser {
                id: 42,
                is_bot: false,
                first_name: "Bob".to_owned(),
                last_name: None,
                username: None,
            }),
            actor_chat: None,
            date: 1_700_000_030,
            old_reaction: vec![TgReactionType::Emoji {
                emoji: "👀".to_owned(),
            }],
            new_reaction: vec![TgReactionType::Emoji {
                emoji: "🎉".to_owned(),
            }],
        }),
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let react_events = body.translate_update_events(&react_upd, None).unwrap();
    assert_eq!(react_events.len(), 2);
    let (added_p, removed_p) = match (&react_events[0], &react_events[1]) {
        (OutboundTelegramEvent::Percept(a), OutboundTelegramEvent::Percept(b)) => (a, b),
        _ => panic!("expected reaction percepts"),
    };
    assert_eq!(added_p.place.as_str(), "tg:dm:42");
    let added_json: Value = serde_json::from_slice(added_p.payload.as_bytes()).unwrap();
    let removed_json: Value = serde_json::from_slice(removed_p.payload.as_bytes()).unwrap();
    assert_eq!(added_json["type"], json!("reaction"));
    assert_eq!(
        added_json["target_message_id"],
        json!(bot_msg_id.to_string())
    );
    assert_eq!(added_json["emoji"], json!("🎉"));
    assert_eq!(added_json["removed"], json!(false));
    assert_eq!(added_json["chat_kind"], json!("dm"));
    assert_eq!(removed_json["type"], json!("reaction"));
    assert_eq!(removed_json["emoji"], json!("👀"));
    assert_eq!(removed_json["removed"], json!(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_transport_http_mock_server_exercises_all_endpoints() {
    #[derive(Clone, Debug)]
    struct CapturedReq {
        path: String,
        body_text: String,
    }

    let captured: Arc<Mutex<Vec<CapturedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_srv = Arc::clone(&captured);

    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(hend) = header_end
                        && buf.len() >= hend + content_len
                    {
                        break;
                    }
                }

                let hend = header_end.unwrap();
                let head = String::from_utf8_lossy(&buf[..hend]);
                let first_line = head.lines().next().unwrap_or("");
                let path = first_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_owned();
                let body_bytes = &buf[hend..hend + content_len];
                let body_text = String::from_utf8_lossy(body_bytes).into_owned();
                cap.lock().unwrap().push(CapturedReq {
                    path: path.clone(),
                    body_text,
                });

                let (status, content_type, resp_body): (&str, &str, Vec<u8>) = if path
                    .ends_with("/getMe")
                {
                    (
                            "200 OK",
                            "application/json",
                            json!({
                                "ok": true,
                                "result": { "id": 555, "is_bot": true, "first_name": "MockBot", "username": "mock_bot" }
                            })
                            .to_string()
                            .into_bytes(),
                        )
                } else if path.ends_with("/getUpdates") {
                    (
                        "200 OK",
                        "application/json",
                        json!({
                            "ok": true,
                            "result": [{
                                "update_id": 9001,
                                "message": {
                                    "message_id": 11,
                                    "date": 1700000000,
                                    "chat": { "id": 42, "type": "private" },
                                    "from": { "id": 42, "is_bot": false, "first_name": "Alice" },
                                    "text": "hello live mock"
                                }
                            }]
                        })
                        .to_string()
                        .into_bytes(),
                    )
                } else if path.ends_with("/sendMediaGroup") {
                    (
                            "200 OK",
                            "application/json",
                            json!({
                                "ok": true,
                                "result": [
                                    { "message_id": 201, "date": 1700000001, "chat": { "id": 42, "type": "private" } },
                                    { "message_id": 202, "date": 1700000001, "chat": { "id": 42, "type": "private" } }
                                ]
                            })
                            .to_string()
                            .into_bytes(),
                        )
                } else if path.ends_with("/sendMessage")
                    || path.ends_with("/sendPhoto")
                    || path.ends_with("/sendSticker")
                    || path.ends_with("/sendPoll")
                {
                    (
                            "200 OK",
                            "application/json",
                            json!({
                                "ok": true,
                                "result": { "message_id": 300, "date": 1700000002, "chat": { "id": 42, "type": "private" } }
                            })
                            .to_string()
                            .into_bytes(),
                        )
                } else if path.ends_with("/getFile") {
                    (
                            "200 OK",
                            "application/json",
                            json!({
                                "ok": true,
                                "result": { "file_id": "f1", "file_unique_id": "uf1", "file_path": "docs/a.txt" }
                            })
                            .to_string()
                            .into_bytes(),
                        )
                } else if path.ends_with("/docs/a.txt") {
                    (
                        "200 OK",
                        "application/octet-stream",
                        b"FILE_CONTENT".to_vec(),
                    )
                } else if path.ends_with("/getChatAdministrators") {
                    (
                        "200 OK",
                        "application/json",
                        json!({ "ok": true, "result": [] }).to_string().into_bytes(),
                    )
                } else {
                    (
                        "200 OK",
                        "application/json",
                        json!({ "ok": true, "result": true })
                            .to_string()
                            .into_bytes(),
                    )
                };

                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.write_all(&resp_body).await;
            });
        }
    });

    let api_base = format!("http://{addr}");
    tokio::task::spawn_blocking(move || {
        let mut transport = LiveTelegramTransport::new(api_base, "test-token-123").unwrap();
        let me = transport.get_me().unwrap();
        assert_eq!(me.id, 555);

        let updates = transport.get_updates(None, 0).unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].update_id, 9001);

        let file_bytes = transport.download_file("f1").unwrap();
        assert_eq!(file_bytes, b"FILE_CONTENT");

        // Exercise full TelegramBody + PersistentBodyRuntime dispatch against live mock HTTP
        let mut runtime = PersistentBodyRuntime::new(None);
        let mut body = TelegramBody::new(BodyId::new("body-telegram"), transport);
        body.init_bot_identity().unwrap();

        let speak_req = Waist2Request::new(
            Some(monoharness_body_sdk::RpcId::Int(1)),
            Waist2Method::ActionExecute,
            make_exec(
                "live-speak",
                "chat.speak",
                "tg:dm:42",
                json!({
                    "text": "Hello live!",
                    "buttons": [[{ "text": "OK", "callback_data": "ok" }]]
                })
                .to_string()
                .into_bytes(),
            ),
        );
        let line = serde_json::to_string(&speak_req).unwrap();
        let reply_line = runtime.dispatch_line(&line, &mut body).unwrap();
        let resp: Waist2Response<monoharness_body_sdk::ActionExecuteResult> =
            serde_json::from_str(&reply_line).unwrap();
        assert!(resp.result.unwrap().accepted);

        // Multipart sendMediaGroup with raw bytes + URL
        let media_req = Waist2Request::new(
            Some(monoharness_body_sdk::RpcId::Int(2)),
            Waist2Method::ActionExecute,
            make_exec(
                "live-album",
                "chat.send_media",
                "tg:dm:42",
                json!({
                    "attachments": [
                        {
                            "kind": "photo",
                            "bytes_base64": BASE64_STANDARD.encode(b"IMG1"),
                            "filename": "p1.jpg"
                        },
                        {
                            "kind": "photo",
                            "url": "https://example.org/p2.jpg"
                        }
                    ]
                })
                .to_string()
                .into_bytes(),
            ),
        );
        let media_reply = runtime
            .dispatch_line(&serde_json::to_string(&media_req).unwrap(), &mut body)
            .unwrap();
        let media_resp: Waist2Response<monoharness_body_sdk::ActionExecuteResult> =
            serde_json::from_str(&media_reply).unwrap();
        assert_eq!(
            media_resp.result.unwrap().receipt.unwrap().delivered_units,
            Some(2)
        );

        // Additional native endpoints
        let t = body.transport_mut();
        t.set_message_reaction(42, 300, Some("👍"), false).unwrap();
        t.send_sticker(
            42,
            None,
            &MediaSource::FileId("stk1".to_owned()),
            None,
            None,
        )
        .unwrap();
        t.send_poll(
            42,
            None,
            &SendPollPayload {
                question: "Pick?".to_owned(),
                options: vec!["A".to_owned(), "B".to_owned()],
                is_anonymous: Some(true),
                kind: PollKind::Regular,
                allows_multiple_answers: Some(false),
                correct_option_id: None,
                reply_to_message_id: None,
            },
        )
        .unwrap();
        t.answer_callback_query("cb-1", Some("Ack"), false).unwrap();
        t.edit_message_text(42, 300, "Edited", None, None).unwrap();
        t.delete_message(42, 300).unwrap();
    })
    .await
    .unwrap();

    server_task.abort();

    let reqs = captured.lock().unwrap();
    let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
    for expected in [
        "/bottest-token-123/getMe",
        "/bottest-token-123/getUpdates",
        "/bottest-token-123/sendChatAction",
        "/bottest-token-123/sendMessage",
        "/bottest-token-123/sendMediaGroup",
        "/bottest-token-123/setMessageReaction",
        "/bottest-token-123/sendSticker",
        "/bottest-token-123/sendPoll",
        "/bottest-token-123/answerCallbackQuery",
        "/bottest-token-123/editMessageText",
        "/bottest-token-123/deleteMessage",
        "/bottest-token-123/getFile",
        "/file/bottest-token-123/docs/a.txt",
    ] {
        assert!(
            paths.contains(&expected),
            "missing expected HTTP call {expected}; got {paths:?}"
        );
    }

    let send_msg_req = reqs
        .iter()
        .find(|r| r.path.ends_with("/sendMessage"))
        .unwrap();
    assert!(send_msg_req.body_text.contains("inline_keyboard"));

    let album_req = reqs
        .iter()
        .find(|r| r.path.ends_with("/sendMediaGroup"))
        .unwrap();
    assert!(album_req.body_text.contains("attach://file_0"));
}

#[test]
fn plugin_config_auto_generates_and_reloads_custom_labels() {
    let temp = tempfile::tempdir().unwrap();
    let cfg_path = temp.path().join("plugins").join("telegram.toml");
    assert!(!cfg_path.exists());

    // First run: creates parent directories and writes commented default telegram.toml
    let first = TelegramPluginConfig::load_or_init_from_path(&cfg_path).unwrap();
    assert_eq!(first, TelegramPluginConfig::default());
    assert!(cfg_path.exists());
    let written = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(written.contains("version = 1"));
    assert!(written.contains("approve_button_label = \"✅ Approve\""));
    assert!(written.contains("deny_button_label = \"❌ Deny\""));

    // Customize telegram.toml and reload on second run
    let custom_toml = r#"
# Custom Telegram plugin configuration
version = 1
default_parse_mode = "HTML"
poll_timeout_secs = 30
auto_typing_on_speak = false
approve_button_label = "Ship It"
deny_button_label = "Abort Action"
"#;
    std::fs::write(&cfg_path, custom_toml).unwrap();

    let second = TelegramPluginConfig::load_or_init_from_path(&cfg_path).unwrap();
    assert_eq!(second.version, 1);
    assert_eq!(second.default_parse_mode.as_deref(), Some("HTML"));
    assert_eq!(second.poll_timeout_secs, 30);
    assert!(!second.auto_typing_on_speak);
    assert_eq!(second.approve_button_label, "Ship It");
    assert_eq!(second.deny_button_label, "Abort Action");

    // Verify configured defaults take effect in TelegramBody (default_parse_mode + auto_typing_on_speak)
    let mut body = TelegramBody::new(
        BodyId::new("body-telegram"),
        RecordingTelegramTransport::default(),
    )
    .with_config(second);

    let speak = body
        .execute(make_exec(
            "act-cfg-speak",
            "chat.speak",
            "tg:dm:42",
            json!({ "text": "<b>Configured</b>" })
                .to_string()
                .into_bytes(),
        ))
        .unwrap();
    assert_eq!(speak.receipt.unwrap().outcome, ReceiptOutcome::Done);

    let calls = body.transport().snapshot_calls();
    assert_eq!(
        calls.len(),
        1,
        "auto_typing_on_speak=false skips sendChatAction"
    );
    assert!(matches!(
        &calls[0],
        RecordedCall::SendMessage { parse_mode: Some(pm), .. } if pm == "HTML"
    ));
}

#[test]
fn binary_auto_initializes_plugin_config_and_state_dir_from_env() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let temp = tempfile::tempdir().unwrap();
    let cfg_path = temp
        .path()
        .join("cfg")
        .join("plugins")
        .join("telegram.toml");
    let state_dir = temp.path().join("state").join("telegram");

    let discover_req = serde_json::to_string(&Waist2Request::new(
        Some(monoharness_body_sdk::RpcId::Int(1)),
        Waist2Method::BodyDiscover,
        BodyDiscoverParams {
            headers: Waist2Headers::new("d-env"),
            body_id: None,
        },
    ))
    .unwrap();
    let shutdown_req = serde_json::to_string(&Waist2Request::new(
        Some(monoharness_body_sdk::RpcId::Int(2)),
        Waist2Method::BodyShutdown,
        monoharness_body_sdk::BodyShutdownParams {
            headers: Waist2Headers::new("s-env"),
            body_id: BodyId::new("body-telegram"),
            reason: None,
        },
    ))
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_body-telegram"))
        .arg("--offline")
        .env("MONOHARNESS_PLUGIN_CONFIG", &cfg_path)
        .env("MONOHARNESS_PLUGIN_STATE_DIR", &state_dir)
        .env_remove("MONOHARNESS_BODY_STATE_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{discover_req}").unwrap();
        writeln!(stdin, "{shutdown_req}").unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        cfg_path.exists(),
        "MONOHARNESS_PLUGIN_CONFIG should be auto-generated"
    );
    assert!(
        state_dir.join("waist2_body_state.json").exists(),
        "MONOHARNESS_PLUGIN_STATE_DIR should store PersistentBodyRuntime state"
    );

    // Every line on stdout must be valid JSON-RPC (no logs/config notices on stdout)
    let stdout_str = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout_str.lines().collect();
    assert_eq!(lines.len(), 2);
    let discover_resp: Waist2Response<monoharness_body_sdk::BodyDiscoverResult> =
        serde_json::from_str(lines[0]).unwrap();
    assert!(
        discover_resp
            .result
            .unwrap()
            .capabilities
            .iter()
            .any(|c| c.id.as_str() == "approval.prompt")
    );
}

#[test]
fn approval_prompt_renders_inline_buttons_and_resolves_via_callback_query() {
    let cfg = TelegramPluginConfig {
        approve_button_label: "Yes, Proceed".to_owned(),
        deny_button_label: "No, Stop".to_owned(),
        ..Default::default()
    };

    let mut body = TelegramBody::new(
        BodyId::new("body-telegram"),
        RecordingTelegramTransport::default(),
    )
    .with_config(cfg);
    body.set_now_ms(1_700_000_500_000);

    // 1. Render generic approval.prompt for an arbitrary held action
    let prompt_res = body
        .execute(make_exec(
            "act-prompt-1",
            "approval.prompt",
            "tg:dm:42",
            json!({
                "action_id": "held-act-99",
                "h_act": "sha256:deadbeef",
                "state_epoch": 7,
                "capability_id": "fs.write",
                "target_places": ["fs:/tmp/demo.txt"],
                "summary": "Write 12 bytes to /tmp/demo.txt",
                "expires_at_ms": 1_700_000_999_000u64
            })
            .to_string()
            .into_bytes(),
        ))
        .unwrap();
    assert!(prompt_res.accepted);
    let prompt_receipt = prompt_res.receipt.unwrap();
    assert_eq!(prompt_receipt.outcome, ReceiptOutcome::Done);
    let prompt_msg_id: i64 = extract_receipt_pids(&prompt_receipt)[0].parse().unwrap();

    let binding = body
        .pending_approval("held-act-99")
        .expect("binding recorded");
    assert_eq!(binding.h_act, "sha256:deadbeef");
    assert_eq!(binding.state_epoch, 7);
    assert_eq!(binding.chat_id, 42);
    assert_eq!(binding.message_id, prompt_msg_id);

    let calls = body.transport().snapshot_calls();
    let sent_prompt = calls
        .iter()
        .find_map(|c| match c {
            RecordedCall::SendMessage {
                chat_id,
                text,
                buttons,
                ..
            } => Some((*chat_id, text.clone(), buttons.clone())),
            _ => None,
        })
        .expect("sendMessage called for approval.prompt");
    assert_eq!(sent_prompt.0, 42);
    assert!(sent_prompt.1.contains("held-act-99"));
    assert!(sent_prompt.1.contains("fs.write"));
    let kb = sent_prompt.2.expect("inline_keyboard present");
    assert_eq!(kb.len(), 1);
    assert_eq!(kb[0].len(), 2);
    assert_eq!(kb[0][0].text, "Yes, Proceed");
    assert_eq!(
        kb[0][0].callback_data.as_deref(),
        Some("monoharness:approval:held-act-99:approve")
    );
    assert_eq!(kb[0][1].text, "No, Stop");
    assert_eq!(
        kb[0][1].callback_data.as_deref(),
        Some("monoharness:approval:held-act-99:deny")
    );

    // 2. Tapping Approve translates to OutboundTelegramEvent::ApprovalResolve (NOT percept/emit)
    let approve_upd = TgUpdate {
        update_id: 501,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: Some(TgCallbackQuery {
            id: "cbq-approve-1".to_owned(),
            from: TgUser {
                id: 9001,
                is_bot: false,
                first_name: "Owner".to_owned(),
                last_name: None,
                username: Some("owner".to_owned()),
            },
            message: Some(TgMessage {
                message_id: prompt_msg_id,
                message_thread_id: None,
                from: None,
                sender_chat: None,
                date: 1_700_000_500,
                chat: TgChat {
                    id: 42,
                    chat_type: "private".to_owned(),
                    title: None,
                    username: None,
                    is_forum: None,
                },
                reply_to_message: None,
                edit_date: None,
                media_group_id: None,
                text: None,
                caption: None,
                photo: None,
                document: None,
                video: None,
                audio: None,
                voice: None,
                sticker: None,
                animation: None,
                location: None,
                venue: None,
                contact: None,
                poll: None,
                new_chat_members: None,
                left_chat_member: None,
            }),
            inline_message_id: None,
            chat_instance: Some("inst-approve".to_owned()),
            data: Some(format!("{APPROVAL_CALLBACK_PREFIX}held-act-99:approve")),
        }),
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };

    let event = body
        .translate_update_event(&approve_upd, None)
        .unwrap()
        .expect("approval event emitted");
    let outbound = match event {
        OutboundTelegramEvent::ApprovalResolve(out) => out,
        other => panic!("expected ApprovalResolve, got {other:?}"),
    };
    assert_eq!(outbound.params.action_id, ActionId::new("held-act-99"));
    assert_eq!(outbound.params.h_act, HAct::new("sha256:deadbeef"));
    assert_eq!(outbound.params.state_epoch, 7);
    assert!(outbound.params.approved);
    assert_eq!(outbound.params.resolver, ActorId::new("tg:user:9001"));
    assert_eq!(
        outbound.params.resolved_at_ms.as_millis(),
        1_700_000_500_000
    );
    assert!(outbound.params.out_of_band_channel);

    assert!(body.transport().snapshot_calls().iter().any(|c| matches!(
        c,
        RecordedCall::AnswerCallbackQuery {
            callback_query_id,
            text: Some(txt),
            ..
        } if callback_query_id == "cbq-approve-1" && txt == "Approval submitted"
    )));

    // 3. Mark resolved -> clears buttons via editMessageText and prevents duplicate resolution
    body.mark_approval_resolved("held-act-99", true, &outbound.params.resolver);
    assert!(body.pending_approval("held-act-99").is_none());
    assert!(body.transport().snapshot_calls().iter().any(|c| matches!(
        c,
        RecordedCall::EditMessageText {
            chat_id: 42,
            message_id,
            text,
            buttons: Some(btns),
            ..
        } if *message_id == prompt_msg_id
            && text.contains("Approved by tg:user:9001")
            && btns.is_empty()
    )));

    // Re-tapping after resolution answers "Approval expired or unknown" and emits nothing
    let stale_res = body.translate_update_event(&approve_upd, None).unwrap();
    assert!(stale_res.is_none());
    assert!(body.transport().snapshot_calls().iter().any(|c| matches!(
        c,
        RecordedCall::AnswerCallbackQuery {
            callback_query_id,
            text: Some(txt),
            ..
        } if callback_query_id == "cbq-approve-1" && txt == "Approval expired or unknown"
    )));

    // 4. Deny button path with per-action custom labels
    let deny_prompt = body
        .execute(make_exec(
            "act-prompt-2",
            "approval.prompt",
            "tg:group:-100555",
            json!({
                "action_id": "held-act-deny",
                "h_act": "sha256:cafebabe",
                "state_epoch": 12,
                "capability_id": "ros2.move",
                "summary": "Move arm",
                "expires_at_ms": 1_700_000_999_000u64,
                "approve_label": "Allow",
                "deny_label": "Reject"
            })
            .to_string()
            .into_bytes(),
        ))
        .unwrap();
    assert_eq!(deny_prompt.receipt.unwrap().outcome, ReceiptOutcome::Done);

    let deny_upd = TgUpdate {
        update_id: 502,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: Some(TgCallbackQuery {
            id: "cbq-deny-1".to_owned(),
            from: TgUser {
                id: 9002,
                is_bot: false,
                first_name: "Reviewer".to_owned(),
                last_name: None,
                username: None,
            },
            message: None,
            inline_message_id: None,
            chat_instance: None,
            data: Some(format!("{APPROVAL_CALLBACK_PREFIX}held-act-deny:deny")),
        }),
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let deny_event = body
        .translate_update_event(&deny_upd, None)
        .unwrap()
        .expect("deny event emitted");
    match deny_event {
        OutboundTelegramEvent::ApprovalResolve(out) => {
            assert_eq!(out.params.action_id, ActionId::new("held-act-deny"));
            assert_eq!(out.params.h_act, HAct::new("sha256:cafebabe"));
            assert_eq!(out.params.state_epoch, 12);
            assert!(!out.params.approved);
            assert_eq!(out.params.resolver, ActorId::new("tg:user:9002"));
        }
        other => panic!("expected ApprovalResolve, got {other:?}"),
    }

    // 5. Normal non-approval callback_query continues emitting percept/emit
    let normal_cb = TgUpdate {
        update_id: 503,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: Some(TgCallbackQuery {
            id: "cbq-normal-1".to_owned(),
            from: TgUser {
                id: 42,
                is_bot: false,
                first_name: "Bob".to_owned(),
                last_name: None,
                username: None,
            },
            message: None,
            inline_message_id: None,
            chat_instance: None,
            data: Some("menu:settings".to_owned()),
        }),
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    match body.translate_update_event(&normal_cb, None).unwrap() {
        Some(OutboundTelegramEvent::Percept(p)) => {
            let v: Value = serde_json::from_slice(p.payload.as_bytes()).unwrap();
            assert_eq!(v["kind"], json!("callback_query"));
            assert_eq!(v["callback_data"], json!("menu:settings"));
        }
        other => panic!("expected normal Percept, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_mock_http_approval_prompt_and_callback_resolve() {
    #[derive(Clone, Debug)]
    struct HttpCall {
        path: String,
        body: String,
    }

    let captured: Arc<Mutex<Vec<HttpCall>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cap_srv = Arc::clone(&captured);

    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&cap_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(hend) = header_end
                        && buf.len() >= hend + content_len
                    {
                        break;
                    }
                }
                let hend = header_end.unwrap();
                let head = String::from_utf8_lossy(&buf[..hend]);
                let path = head
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_owned();
                let body = String::from_utf8_lossy(&buf[hend..hend + content_len]).into_owned();
                cap.lock().unwrap().push(HttpCall {
                    path: path.clone(),
                    body,
                });

                let resp_json = if path.ends_with("/sendMessage") {
                    json!({
                        "ok": true,
                        "result": { "message_id": 888, "date": 1700000500, "chat": { "id": 42, "type": "private" } }
                    })
                } else {
                    json!({ "ok": true, "result": true })
                };
                let bytes = resp_json.to_string().into_bytes();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.write_all(&bytes).await;
            });
        }
    });

    let api_base = format!("http://{addr}");
    tokio::task::spawn_blocking(move || {
        let transport = LiveTelegramTransport::new(api_base, "tok-approval").unwrap();
        let mut body = TelegramBody::new(BodyId::new("body-telegram"), transport);
        body.set_now_ms(1_700_000_600_000);

        let res = body
            .execute(make_exec(
                "act-http-ap",
                "approval.prompt",
                "tg:dm:42",
                json!({
                    "action_id": "http-held-1",
                    "h_act": "sha256:112233",
                    "state_epoch": 3,
                    "capability_id": "shell.exec",
                    "summary": "Run echo hello",
                    "expires_at_ms": 1_700_000_900_000u64
                })
                .to_string()
                .into_bytes(),
            ))
            .unwrap();
        assert_eq!(res.receipt.unwrap().outcome, ReceiptOutcome::Done);

        let upd = TgUpdate {
            update_id: 700,
            message: None,
            edited_message: None,
            channel_post: None,
            edited_channel_post: None,
            callback_query: Some(TgCallbackQuery {
                id: "cbq-http-1".to_owned(),
                from: TgUser {
                    id: 777,
                    is_bot: false,
                    first_name: "Alice".to_owned(),
                    last_name: None,
                    username: None,
                },
                message: None,
                inline_message_id: None,
                chat_instance: None,
                data: Some("monoharness:approval:http-held-1:approve".to_owned()),
            }),
            message_reaction: None,
            message_reaction_count: None,
            poll_answer: None,
            my_chat_member: None,
        };
        let ev = body.translate_update_event(&upd, None).unwrap().unwrap();
        match ev {
            OutboundTelegramEvent::ApprovalResolve(out) => {
                assert_eq!(out.params.action_id, ActionId::new("http-held-1"));
                assert_eq!(out.params.h_act, HAct::new("sha256:112233"));
                assert_eq!(out.params.state_epoch, 3);
                assert!(out.params.approved);
                assert_eq!(out.params.resolver, ActorId::new("tg:user:777"));
                body.mark_approval_resolved("http-held-1", true, &out.params.resolver);
            }
            other => panic!("expected ApprovalResolve, got {other:?}"),
        }
    })
    .await
    .unwrap();

    srv.abort();

    let calls = captured.lock().unwrap();
    let send_msg = calls
        .iter()
        .find(|c| c.path.ends_with("/sendMessage"))
        .expect("sendMessage called");
    let send_val: Value = serde_json::from_str(&send_msg.body).unwrap();
    assert_eq!(
        send_val["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
        json!("monoharness:approval:http-held-1:approve")
    );
    assert_eq!(
        send_val["reply_markup"]["inline_keyboard"][0][1]["callback_data"],
        json!("monoharness:approval:http-held-1:deny")
    );

    let ack = calls
        .iter()
        .find(|c| c.path.ends_with("/answerCallbackQuery"))
        .expect("answerCallbackQuery called");
    let ack_val: Value = serde_json::from_str(&ack.body).unwrap();
    assert_eq!(ack_val["text"], json!("Approval submitted"));

    assert!(calls.iter().any(|c| c.path.ends_with("/editMessageText")));
}

#[test]
fn approval_prompt_with_60_char_action_id_fits_telegram_64_byte_callback_limit() {
    let long_action_id = format!("assistant-{}", "a".repeat(50));
    assert_eq!(long_action_id.len(), 60);
    let mut body = TelegramBody::new(
        BodyId::new("body-tg"),
        RecordingTelegramTransport::default(),
    );
    body.set_now_ms(1_700_000_500_000);

    let res = body
        .execute(make_exec(
            "disp-long-1",
            "approval.prompt",
            "tg:dm:42",
            json!({
                "action_id": long_action_id,
                "h_act": "sha256:cafebabe",
                "state_epoch": 3,
                "capability_id": "fs.write",
                "summary": "Write file",
                "expires_at_ms": 1_700_000_999_000u64,
                "approve_label": "Approve",
                "deny_label": "Deny",
            })
            .to_string()
            .into_bytes(),
        ))
        .expect("approval.prompt executes");
    assert!(res.accepted);
    let prompt_msg_id: i64 = extract_receipt_pids(&res.receipt.unwrap())[0]
        .parse()
        .unwrap();

    let kb = body
        .transport()
        .snapshot_calls()
        .into_iter()
        .find_map(|c| match c {
            RecordedCall::SendMessage { buttons, .. } => buttons,
            _ => None,
        })
        .expect("inline keyboard present");
    let approve_data = kb[0][0]
        .callback_data
        .clone()
        .expect("approve callback_data");
    let deny_data = kb[0][1].callback_data.clone().expect("deny callback_data");
    assert!(
        approve_data.len() <= 64,
        "approve callback_data must be <= 64 bytes (got {}): {approve_data}",
        approve_data.len()
    );
    assert!(
        deny_data.len() <= 64,
        "deny callback_data must be <= 64 bytes (got {}): {deny_data}",
        deny_data.len()
    );

    let upd = TgUpdate {
        update_id: 901,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: Some(TgCallbackQuery {
            id: "cbq-long-1".to_owned(),
            from: TgUser {
                id: 9001,
                is_bot: false,
                first_name: "Owner".to_owned(),
                last_name: None,
                username: Some("owner".to_owned()),
            },
            message: Some(TgMessage {
                message_id: prompt_msg_id,
                message_thread_id: None,
                from: None,
                sender_chat: None,
                date: 1_700_000_500,
                chat: TgChat {
                    id: 42,
                    chat_type: "private".to_owned(),
                    title: None,
                    username: None,
                    is_forum: None,
                },
                reply_to_message: None,
                edit_date: None,
                media_group_id: None,
                text: None,
                caption: None,
                photo: None,
                document: None,
                video: None,
                audio: None,
                voice: None,
                sticker: None,
                animation: None,
                location: None,
                venue: None,
                contact: None,
                poll: None,
                new_chat_members: None,
                left_chat_member: None,
            }),
            inline_message_id: None,
            chat_instance: Some("inst-long".to_owned()),
            data: Some(approve_data),
        }),
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let ev = body
        .translate_update_event(&upd, None)
        .unwrap()
        .expect("approval resolve emitted");
    match ev {
        OutboundTelegramEvent::ApprovalResolve(out) => {
            assert_eq!(out.params.action_id, ActionId::new(long_action_id));
            assert!(out.params.approved);
        }
        other => panic!("expected ApprovalResolve, got {other:?}"),
    }
}

type SeenRequests = Arc<Mutex<Vec<(String, std::time::Instant)>>>;

/// Fake Telegram HTTP server on a std listener: `handler(path)` returns `(status, body)`;
/// every request path and arrival time is recorded.
fn fake_telegram(
    handler: impl Fn(&str, usize) -> Option<(u16, String)> + Send + Sync + 'static,
) -> (String, SeenRequests) {
    fake_telegram_with_body(move |path, _, n| handler(path, n))
}

/// Like [`fake_telegram`], with the body of each request.
fn fake_telegram_with_body(
    handler: impl Fn(&str, &[u8], usize) -> Option<(u16, String)> + Send + Sync + 'static,
) -> (String, SeenRequests) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: SeenRequests = Arc::default();
    let seen_bg = Arc::clone(&seen);
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let seen = Arc::clone(&seen_bg);
            let handler = Arc::clone(&handler);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    let h = h.trim_end().to_owned();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let n = {
                    let mut s = seen.lock().unwrap();
                    s.push((path.clone(), std::time::Instant::now()));
                    s.len()
                };
                match handler(&path, &body, n) {
                    Some((status, body)) => {
                        let resp = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    None => std::thread::sleep(std::time::Duration::from_secs(30)),
                }
            });
        }
    });
    (format!("http://{addr}"), seen)
}

#[test]
fn rate_limited_calls_carry_retry_after_and_set_the_poll_backoff() {
    let body = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 14","parameters":{"retry_after":14}}"#;
    let (base, _seen) = fake_telegram(move |_, _| Some((429, body.to_owned())));
    let mut t = LiveTelegramTransport::new(base, "123:abc").unwrap();
    let err = t.get_updates(None, 0).unwrap_err();
    assert_eq!(body_telegram::retry_after_secs(&err), Some(14), "{err}");
    assert_eq!(
        body_telegram::poll_error_backoff(&err),
        std::time::Duration::from_secs(14)
    );
    let err = t.get_me().unwrap_err();
    assert_eq!(body_telegram::retry_after_secs(&err), Some(14), "{err}");
    assert!(!err.contains("123:abc"), "token redacted: {err}");
    // Errors without retry_after keep the short pause.
    assert_eq!(
        body_telegram::poll_error_backoff("telegram getUpdates request error: timeout"),
        std::time::Duration::from_secs(2)
    );
}

#[test]
fn handshake_is_answered_while_getme_never_returns() {
    use std::io::{BufRead, BufReader, Write as _};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    // The fake Telegram accepts every request and never answers (like a stuck network).
    let (base, seen) = fake_telegram(|_, _| None);
    let temp = tempfile::tempdir().unwrap();
    let state_dir = temp.path().join("state");
    let discover = serde_json::to_string(&Waist2Request::new(
        Some(monoharness_body_sdk::RpcId::Int(1)),
        Waist2Method::BodyDiscover,
        BodyDiscoverParams {
            headers: Waist2Headers::new("d-hs"),
            body_id: None,
        },
    ))
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_body-telegram"))
        .args(["--api-base", &base, "--token-env", "TG_TEST_TOKEN"])
        .env("TG_TEST_TOKEN", "123:abc")
        .env("MONOHARNESS_PLUGIN_CONFIG", temp.path().join("tg.toml"))
        .env("MONOHARNESS_PLUGIN_STATE_DIR", &state_dir)
        .env_remove("MONOHARNESS_BODY_STATE_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{discover}").unwrap();
    stdin.flush().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("body.discover answered within 10 s despite a stuck getMe");
    assert!(line.contains("capabilities"), "{line}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "handshake took {:?}",
        started.elapsed()
    );
    // The call goes out beside the handshake, so it may come a little later.
    let asked = || (seen.lock().unwrap().iter()).any(|(path, _)| path.ends_with("/getMe"));
    while !asked() && started.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(asked());
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
}

/// Telegram forgets a message once a later one is asked for, so that waits until it is kept.
#[test]
fn a_message_the_gateway_could_not_take_is_read_again() {
    use std::io::{BufRead, BufReader, Write as _};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let (base, _seen) = fake_telegram_with_body(|path, body, _| {
        let result = if path.ends_with("/getMe") {
            json!({ "id": 7, "is_bot": true, "first_name": "Bot", "username": "bot" })
        } else {
            let asked: Value = serde_json::from_slice(body).unwrap_or_default();
            if asked["offset"].as_i64().unwrap_or(0) <= 5 {
                let alice = json!({ "id": 42, "is_bot": false, "first_name": "Alice" });
                json!([{ "update_id": 5, "message": {
                    "message_id": 1, "from": alice, "text": "hello",
                    "chat": { "id": 42, "type": "private", "first_name": "Alice" },
                    "date": 4_000_000_000_i64,
                } }])
            } else {
                std::thread::sleep(Duration::from_millis(50));
                json!([])
            }
        };
        Some((200, json!({ "ok": true, "result": result }).to_string()))
    });
    let temp = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_body-telegram"))
        .args(["--api-base", &base, "--token-env", "TG_TEST_TOKEN"])
        .env("TG_TEST_TOKEN", "123:abc")
        .env("MONOHARNESS_PLUGIN_CONFIG", temp.path().join("tg.toml"))
        .env("MONOHARNESS_PLUGIN_STATE_DIR", temp.path().join("state"))
        .env_remove("MONOHARNESS_BODY_STATE_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let said: Value = serde_json::from_str(&line).unwrap();
            if said["method"] == "percept/emit" {
                let _ = tx.send(said["id"].clone());
            }
        }
    });
    let emitted = || rx.recv_timeout(Duration::from_secs(5));

    let first = emitted().expect("the message");
    let busy = json!({ "code": -32099, "message": "ingress queue back-pressure" });
    let answer = json!({ "jsonrpc": "2.0", "id": first, "error": busy });
    writeln!(stdin, "{answer}").unwrap();
    let again = emitted().expect("the message once more");
    let answer = json!({ "jsonrpc": "2.0", "id": again, "result": { "accepted": true } });
    writeln!(stdin, "{answer}").unwrap();
    let more = rx.recv_timeout(Duration::from_millis(1_500));
    let _ = child.kill();
    let _ = child.wait();
    assert!(more.is_err(), "a kept message is not read again");
}

#[test]
fn status_json_reports_the_missing_token_secret() {
    use std::process::Command;
    let out = Command::new(env!("CARGO_BIN_EXE_body-telegram"))
        .args(["status", "--json", "--token-env", "TG_STATUS_NO_SUCH_TOKEN"])
        .env_remove("TG_STATUS_NO_SUCH_TOKEN")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ready"], json!(false));
    assert_eq!(v["needs"], json!(["secret:TG_STATUS_NO_SUCH_TOKEN"]));
    let out = Command::new(env!("CARGO_BIN_EXE_body-telegram"))
        .args(["status", "--json", "--token-env", "TG_STATUS_TOKEN"])
        .env("TG_STATUS_TOKEN", "x")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ready"], json!(true));
}

#[test]
fn inbound_sets_addressees_and_audience_for_dm_group_mention_reply_and_ambient() {
    let mut transport = RecordingTelegramTransport::new(777_000, "mono_tg_bot");
    transport.admins.insert(-100_999, Vec::new());
    let mut body = TelegramBody::new(BodyId::new("body-telegram"), transport)
        .with_boot_timestamp_ms(1_700_000_000_000);
    body.init_bot_identity().unwrap();

    // Send a bot message into the group so EchoRegistry tracks its message_id.
    let sent = body
        .execute(make_exec(
            "act-tg-bot-echo",
            "chat.speak",
            "tg:group:-100999",
            json!({ "text": "Bot announcement" })
                .to_string()
                .into_bytes(),
        ))
        .unwrap();
    let bot_echo_id: i64 = extract_receipt_pids(&sent.receipt.unwrap())[0]
        .parse()
        .unwrap();

    let alice = TgUser {
        id: 42,
        is_bot: false,
        first_name: "Alice".to_owned(),
        last_name: None,
        username: Some("alice".to_owned()),
    };
    let bob = TgUser {
        id: 88,
        is_bot: false,
        first_name: "Bob".to_owned(),
        last_name: None,
        username: Some("bob".to_owned()),
    };
    let bot_user = TgUser {
        id: 777_000,
        is_bot: true,
        first_name: "TestBot".to_owned(),
        last_name: None,
        username: Some("mono_tg_bot".to_owned()),
    };

    let make_msg =
        |message_id: i64, chat: TgChat, from: TgUser, text: &str, reply_to: Option<TgMessage>| {
            TgMessage {
                message_id,
                message_thread_id: None,
                from: Some(from),
                sender_chat: None,
                date: 1_700_000_100 + message_id,
                chat,
                reply_to_message: reply_to.map(Box::new),
                edit_date: None,
                media_group_id: None,
                text: Some(text.to_owned()),
                caption: None,
                photo: None,
                document: None,
                video: None,
                audio: None,
                voice: None,
                sticker: None,
                animation: None,
                location: None,
                venue: None,
                contact: None,
                poll: None,
                new_chat_members: None,
                left_chat_member: None,
            }
        };

    let dm_chat = || TgChat {
        id: 42,
        chat_type: "private".to_owned(),
        title: None,
        username: Some("alice".to_owned()),
        is_forum: None,
    };
    let group_chat = || TgChat {
        id: -100_999,
        chat_type: "supergroup".to_owned(),
        title: Some("Devs".to_owned()),
        username: None,
        is_forum: None,
    };

    // 1. Private DM includes "soul" in both addressees and audience.
    let dm_upd = TgUpdate {
        update_id: 10,
        message: Some(make_msg(10, dm_chat(), alice.clone(), "hi there", None)),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let dm_percept = body
        .translate_update(&dm_upd, None)
        .unwrap()
        .expect("DM percept");
    assert_eq!(dm_percept.addressees, vec![ActorId::new("soul")]);
    assert!(
        dm_percept
            .audience
            .as_ref()
            .expect("DM audience")
            .contains(&ActorId::new("soul"))
    );
    // A DM audience is exactly {sender, soul}: no `tg:bot:*` account, so the same person's
    // DMs on different adapters share one audience under `VisibleScope`.
    let dm_aud = dm_percept.audience.as_ref().expect("DM audience");
    assert_eq!(dm_aud.members.len(), 2);
    assert!(
        dm_aud
            .members
            .iter()
            .all(|m| !m.as_str().starts_with("tg:bot:"))
    );

    // 2. Group @mention includes "soul" in addressees.
    let mention_upd = TgUpdate {
        update_id: 11,
        message: Some(make_msg(
            11,
            group_chat(),
            alice.clone(),
            "Hey @mono_tg_bot check this",
            None,
        )),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let mention_percept = body
        .translate_update(&mention_upd, None)
        .unwrap()
        .expect("mention percept");
    assert!(mention_percept.addressees.contains(&ActorId::new("soul")));

    // 3a. Group reply-to-bot (by bot user identity) includes "soul" in addressees.
    let reply_bot_user = make_msg(900, group_chat(), bot_user, "previous bot msg", None);
    let reply_user_upd = TgUpdate {
        update_id: 12,
        message: Some(make_msg(
            12,
            group_chat(),
            alice.clone(),
            "thanks!",
            Some(reply_bot_user),
        )),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let reply_user_percept = body
        .translate_update(&reply_user_upd, None)
        .unwrap()
        .expect("reply-to-bot-user percept");
    assert_eq!(reply_user_percept.addressees, vec![ActorId::new("soul")]);

    // 3b. Group reply-to-bot (by EchoRegistry message_id) includes "soul" in addressees.
    let reply_echo_msg = make_msg(
        bot_echo_id,
        group_chat(),
        bob.clone(),
        "Bot announcement",
        None,
    );
    let reply_echo_upd = TgUpdate {
        update_id: 13,
        message: Some(make_msg(
            13,
            group_chat(),
            alice.clone(),
            "got it",
            Some(reply_echo_msg),
        )),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let reply_echo_percept = body
        .translate_update(&reply_echo_upd, None)
        .unwrap()
        .expect("reply-to-echo percept");
    assert_eq!(reply_echo_percept.addressees, vec![ActorId::new("soul")]);

    // 4. Ambient group messages (plain and replying to another human) leave addressees empty.
    let ambient_upd = TgUpdate {
        update_id: 14,
        message: Some(make_msg(
            14,
            group_chat(),
            alice.clone(),
            "lunch anyone?",
            None,
        )),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let ambient_percept = body
        .translate_update(&ambient_upd, None)
        .unwrap()
        .expect("ambient group percept");
    assert!(ambient_percept.addressees.is_empty());

    let human_msg = make_msg(901, group_chat(), bob, "sure, ramen?", None);
    let ambient_reply_upd = TgUpdate {
        update_id: 15,
        message: Some(make_msg(
            15,
            group_chat(),
            alice,
            "sounds good",
            Some(human_msg),
        )),
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    };
    let ambient_reply_percept = body
        .translate_update(&ambient_reply_upd, None)
        .unwrap()
        .expect("ambient reply-to-human percept");
    assert!(ambient_reply_percept.addressees.is_empty());
}

fn empty_update(update_id: i64) -> TgUpdate {
    TgUpdate {
        update_id,
        message: None,
        edited_message: None,
        channel_post: None,
        edited_channel_post: None,
        callback_query: None,
        message_reaction: None,
        message_reaction_count: None,
        poll_answer: None,
        my_chat_member: None,
    }
}

fn empty_msg(message_id: i64, chat: TgChat, date: i64) -> TgMessage {
    TgMessage {
        message_id,
        message_thread_id: None,
        from: None,
        sender_chat: None,
        date,
        chat,
        reply_to_message: None,
        edit_date: None,
        media_group_id: None,
        text: None,
        caption: None,
        photo: None,
        document: None,
        video: None,
        animation: None,
        audio: None,
        voice: None,
        sticker: None,
        location: None,
        venue: None,
        contact: None,
        poll: None,
        new_chat_members: None,
        left_chat_member: None,
    }
}

#[test]
fn channel_posts_reaction_counts_and_membership_updates_are_read_only() {
    let channel = TgChat {
        id: -100555,
        chat_type: "channel".to_owned(),
        title: Some("Mono News".to_owned()),
        username: Some("mononews".to_owned()),
        is_forum: None,
    };
    let mut body = TelegramBody::new(
        BodyId::new(DEFAULT_BODY_ID),
        RecordingTelegramTransport::default(),
    )
    .with_boot_timestamp_ms(1_760_000_000_000);

    // channel_post -> tg:channel:<id>, chat_kind: "channel", read-only
    let mut post = empty_msg(10, channel.clone(), 1_760_000_001);
    post.sender_chat = Some(channel.clone());
    post.text = Some("Hello subscribers".to_owned());
    let mut upd = empty_update(1);
    upd.channel_post = Some(post);
    let p = body.translate_update(&upd, None).unwrap().unwrap();
    assert_eq!(p.place.as_str(), "tg:channel:-100555");
    assert!(p.addressees.is_empty());
    let j: Value = serde_json::from_slice(p.payload.as_bytes()).unwrap();
    assert_eq!(j["type"], "text");
    assert_eq!(j["chat_kind"], "channel");
    assert_eq!(j["chat_title"], "Mono News");
    assert_eq!(j["sender_name"], "Mono News");
    assert!(j.get("history").is_none());

    // edited_channel_post -> type: "edit"
    let mut edited = empty_msg(10, channel.clone(), 1_760_000_001);
    edited.edit_date = Some(1_760_000_010);
    edited.text = Some("Hello updated".to_owned());
    let mut eupd = empty_update(2);
    eupd.edited_channel_post = Some(edited);
    let ep = body.translate_update(&eupd, None).unwrap().unwrap();
    let ej: Value = serde_json::from_slice(ep.payload.as_bytes()).unwrap();
    assert_eq!(ej["type"], "edit");
    assert_eq!(ej["target_message_id"], "10");
    assert_eq!(ej["text"], "Hello updated");
    assert_eq!(ej["chat_kind"], "channel");

    // message_reaction_count -> reaction percept with counts
    let mut rcupd = empty_update(3);
    rcupd.message_reaction_count = Some(TgMessageReactionCountUpdated {
        chat: channel.clone(),
        message_id: 10,
        date: 1_760_000_020,
        reactions: vec![TgReactionCount {
            reaction_type: TgReactionType::Emoji {
                emoji: "🔥".to_owned(),
            },
            total_count: 7,
        }],
    });
    let rcp = body.translate_update(&rcupd, None).unwrap().unwrap();
    let rcj: Value = serde_json::from_slice(rcp.payload.as_bytes()).unwrap();
    assert_eq!(rcj["type"], "reaction");
    assert_eq!(rcj["target_message_id"], "10");
    assert_eq!(rcj["counts"][0]["emoji"], "🔥");
    assert_eq!(rcj["counts"][0]["count"], 7);

    // my_chat_member is accepted cleanly without spamming percepts
    let mut mupd = empty_update(4);
    mupd.my_chat_member = Some(TgChatMemberUpdated {
        chat: channel,
        from: TgUser {
            id: 1,
            is_bot: false,
            first_name: "Admin".to_owned(),
            last_name: None,
            username: None,
        },
        date: 1_760_000_030,
        old_chat_member: TgChatMember {
            status: "left".to_owned(),
            user: TgUser {
                id: 777_000,
                is_bot: true,
                first_name: "Bot".to_owned(),
                last_name: None,
                username: None,
            },
        },
        new_chat_member: TgChatMember {
            status: "administrator".to_owned(),
            user: TgUser {
                id: 777_000,
                is_bot: true,
                first_name: "Bot".to_owned(),
                last_name: None,
                username: None,
            },
        },
    });
    assert!(
        body.translate_update_events(&mupd, None)
            .unwrap()
            .is_empty()
    );

    // Channel place is read-only: actions targeting tg:channel:<id> are refused.
    let res = body
        .execute(ActionExecuteParams {
            headers: Waist2Headers::new("act-tg-ch"),
            action_id: ActionId::new("act-tg-ch"),
            capability_id: CapabilityId::new("chat.speak"),
            places: vec![PlaceId::new("tg:channel:-100555")],
            audience: Audience::new([ActorId::new("soul")]),
            payload: OpaquePayload::from_bytes(b"nope"),
            timeout_ms: Some(5_000),
            h_act: None,
        })
        .unwrap();
    assert_eq!(res.receipt.unwrap().outcome, ReceiptOutcome::Refused);
}

#[test]
fn twelve_hour_rule_and_animated_sticker_thumbnails_and_media_types() {
    let boot_secs: i64 = 1_760_000_000;
    let dm = TgChat {
        id: 42,
        chat_type: "private".to_owned(),
        title: None,
        username: None,
        is_forum: None,
    };
    let alice = TgUser {
        id: 42,
        is_bot: false,
        first_name: "Alice".to_owned(),
        last_name: Some("Tan".to_owned()),
        username: None,
    };
    let mut transport = RecordingTelegramTransport::default();
    transport
        .files
        .insert("thumb-id".to_owned(), b"WEBP_THUMB".to_vec());
    transport
        .files
        .insert("tgs-raw".to_owned(), b"RAW_TGS_DO_NOT_USE".to_vec());
    transport
        .files
        .insert("img-id".to_owned(), b"JPEG".to_vec());
    let mut body = TelegramBody::new(BodyId::new(DEFAULT_BODY_ID), transport)
        .with_boot_timestamp_ms((boot_secs as u64) * 1_000);

    // 11h ago -> live (NOT history), keeps soul addressee.
    let mut m_11h = empty_msg(1, dm.clone(), boot_secs - 11 * 3600);
    m_11h.from = Some(alice.clone());
    m_11h.text = Some("pagi".to_owned());
    let mut u1 = empty_update(1);
    u1.message = Some(m_11h);
    let p1 = body.translate_update(&u1, None).unwrap().unwrap();
    let j1: Value = serde_json::from_slice(p1.payload.as_bytes()).unwrap();
    assert!(j1.get("history").is_none());
    assert_eq!(j1["sender_name"], "Alice Tan");
    assert_eq!(p1.addressees, vec![ActorId::new("soul")]);

    // 13h ago with image -> history: true, empty addressees, metadata_only (no download).
    let mut m_13h = empty_msg(2, dm.clone(), boot_secs - 13 * 3600);
    m_13h.from = Some(alice.clone());
    m_13h.caption = Some("semalam".to_owned());
    m_13h.photo = Some(vec![TgPhotoSize {
        file_id: "img-id".to_owned(),
        file_unique_id: "u1".to_owned(),
        width: 100,
        height: 100,
        file_size: Some(4),
    }]);
    let mut u2 = empty_update(2);
    u2.message = Some(m_13h);
    let p2 = body.translate_update(&u2, None).unwrap().unwrap();
    let j2: Value = serde_json::from_slice(p2.payload.as_bytes()).unwrap();
    assert_eq!(j2["history"], true);
    assert_eq!(j2["type"], "media");
    assert_eq!(j2["kind"], "image");
    assert_eq!(j2["caption"], "semalam");
    assert_eq!(j2["media"]["custody"], "metadata_only");
    assert!(p2.addressees.is_empty());

    // Animated (.tgs) sticker with thumbnail -> sends static thumbnail bytes with is_animated: true.
    let mut m_stk = empty_msg(3, dm.clone(), boot_secs + 1);
    m_stk.from = Some(alice.clone());
    m_stk.sticker = Some(TgSticker {
        file_id: "tgs-raw".to_owned(),
        file_unique_id: "s1".to_owned(),
        width: 512,
        height: 512,
        is_animated: true,
        is_video: false,
        thumbnail: Some(TgPhotoSize {
            file_id: "thumb-id".to_owned(),
            file_unique_id: "t1".to_owned(),
            width: 128,
            height: 128,
            file_size: Some(10),
        }),
        emoji: Some("😂".to_owned()),
        set_name: None,
        file_size: Some(99),
    });
    let mut u3 = empty_update(3);
    u3.message = Some(m_stk);
    let p3 = body.translate_update(&u3, None).unwrap().unwrap();
    let j3: Value = serde_json::from_slice(p3.payload.as_bytes()).unwrap();
    assert_eq!(j3["type"], "sticker");
    assert_eq!(j3["is_animated"], true);
    assert_eq!(j3["emoji"], "😂");
    assert_eq!(j3["mime_type"], "image/webp");
    assert_eq!(j3["media"]["custody"], "inline_base64");
    assert_eq!(j3["media"]["byte_len"], b"WEBP_THUMB".len());

    // Video (.webm) sticker without thumbnail -> metadata_only with is_animated: true.
    let mut m_vstk = empty_msg(4, dm.clone(), boot_secs + 2);
    m_vstk.from = Some(alice.clone());
    m_vstk.sticker = Some(TgSticker {
        file_id: "tgs-raw".to_owned(),
        file_unique_id: "s2".to_owned(),
        width: 512,
        height: 512,
        is_animated: false,
        is_video: true,
        thumbnail: None,
        emoji: None,
        set_name: None,
        file_size: Some(99),
    });
    let mut u4 = empty_update(4);
    u4.message = Some(m_vstk);
    let p4 = body.translate_update(&u4, None).unwrap().unwrap();
    let j4: Value = serde_json::from_slice(p4.payload.as_bytes()).unwrap();
    assert_eq!(j4["type"], "sticker");
    assert_eq!(j4["is_animated"], true);
    assert_eq!(j4["media"]["custody"], "metadata_only");

    // Animation (gif), location, contact, poll_create shapes.
    let mut m_gif = empty_msg(5, dm.clone(), boot_secs + 3);
    m_gif.from = Some(alice.clone());
    m_gif.animation = Some(TgAnimation {
        file_id: "img-id".to_owned(),
        file_unique_id: "a1".to_owned(),
        width: 320,
        height: 240,
        duration: 2,
        file_name: Some("wave.mp4".to_owned()),
        mime_type: Some("video/mp4".to_owned()),
        file_size: Some(4),
    });
    let mut u5 = empty_update(5);
    u5.message = Some(m_gif);
    let j5: Value = serde_json::from_slice(
        body.translate_update(&u5, None)
            .unwrap()
            .unwrap()
            .payload
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(j5["type"], "media");
    assert_eq!(j5["kind"], "gif");
    assert_eq!(j5["seconds"], 2);

    let mut m_loc = empty_msg(6, dm.clone(), boot_secs + 4);
    m_loc.from = Some(alice.clone());
    m_loc.venue = Some(TgVenue {
        location: TgLocation {
            latitude: -6.2,
            longitude: 106.8,
        },
        title: "Monas".to_owned(),
        address: "Jakarta".to_owned(),
    });
    let mut u6 = empty_update(6);
    u6.message = Some(m_loc);
    let j6: Value = serde_json::from_slice(
        body.translate_update(&u6, None)
            .unwrap()
            .unwrap()
            .payload
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(j6["type"], "location");
    assert_eq!(j6["name"], "Monas");
    assert_eq!(j6["address"], "Jakarta");

    let mut m_ct = empty_msg(7, dm.clone(), boot_secs + 5);
    m_ct.from = Some(alice.clone());
    m_ct.contact = Some(TgContact {
        phone_number: "+6281234".to_owned(),
        first_name: "Budi".to_owned(),
        last_name: None,
    });
    let mut u7 = empty_update(7);
    u7.message = Some(m_ct);
    let j7: Value = serde_json::from_slice(
        body.translate_update(&u7, None)
            .unwrap()
            .unwrap()
            .payload
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(j7["type"], "contact");
    assert_eq!(j7["display_name"], "Budi");
    assert_eq!(j7["phone"], "+6281234");

    let mut m_poll = empty_msg(8, dm, boot_secs + 6);
    m_poll.from = Some(alice);
    m_poll.poll = Some(TgPoll {
        id: "p1".to_owned(),
        question: "Makan apa?".to_owned(),
        options: vec![
            TgPollOption {
                text: "Sate".to_owned(),
                voter_count: 0,
            },
            TgPollOption {
                text: "Bakso".to_owned(),
                voter_count: 0,
            },
        ],
        allows_multiple_answers: false,
    });
    let mut u8 = empty_update(8);
    u8.message = Some(m_poll);
    let j8: Value = serde_json::from_slice(
        body.translate_update(&u8, None)
            .unwrap()
            .unwrap()
            .payload
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(j8["type"], "poll_create");
    assert_eq!(j8["question"], "Makan apa?");
    assert_eq!(j8["options"], json!(["Sate", "Bakso"]));

    // poll_answer maps option_ids to labels, and empty option_ids retracts the vote.
    let mut u_vote = empty_update(9);
    u_vote.poll_answer = Some(TgPollAnswer {
        poll_id: "p1".to_owned(),
        voter_chat: None,
        user: Some(TgUser {
            id: 42,
            is_bot: false,
            first_name: "Alice".to_owned(),
            last_name: Some("Tan".to_owned()),
            username: None,
        }),
        option_ids: vec![1],
    });
    let pv = body.translate_update(&u_vote, None).unwrap().unwrap();
    let jv: Value = serde_json::from_slice(pv.payload.as_bytes()).unwrap();
    assert_eq!(jv["type"], "poll_vote");
    assert_eq!(jv["poll_message_id"], "8");
    assert_eq!(jv["selected_options"], json!(["Bakso"]));

    let mut u_retract = empty_update(10);
    u_retract.poll_answer = Some(TgPollAnswer {
        poll_id: "p1".to_owned(),
        voter_chat: None,
        user: Some(TgUser {
            id: 42,
            is_bot: false,
            first_name: "Alice".to_owned(),
            last_name: Some("Tan".to_owned()),
            username: None,
        }),
        option_ids: vec![],
    });
    let pr = body.translate_update(&u_retract, None).unwrap().unwrap();
    let jr: Value = serde_json::from_slice(pr.payload.as_bytes()).unwrap();
    assert_eq!(jr["type"], "poll_vote");
    assert_eq!(jr["poll_message_id"], "8");
    assert_eq!(jr["selected_options"], json!([]));

    // video, voice, and audio receive contract shapes.
    let dm2 = TgChat {
        id: 42,
        chat_type: "private".to_owned(),
        title: None,
        username: None,
        is_forum: None,
    };
    let alice2 = TgUser {
        id: 42,
        is_bot: false,
        first_name: "Alice".to_owned(),
        last_name: None,
        username: None,
    };
    let mut m_vid = empty_msg(11, dm2.clone(), boot_secs + 7);
    m_vid.from = Some(alice2.clone());
    m_vid.video = Some(TgVideo {
        file_id: "img-id".to_owned(),
        file_unique_id: "v1".to_owned(),
        width: 640,
        height: 480,
        duration: 5,
        file_name: Some("clip.mp4".to_owned()),
        mime_type: Some("video/mp4".to_owned()),
        file_size: Some(4),
    });
    let mut u_vid = empty_update(11);
    u_vid.message = Some(m_vid);
    let j_vid: Value = serde_json::from_slice(
        body.translate_update(&u_vid, None)
            .unwrap()
            .unwrap()
            .payload
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(j_vid["type"], "media");
    assert_eq!(j_vid["kind"], "video");
    assert_eq!(j_vid["seconds"], 5);

    let mut m_vox = empty_msg(12, dm2.clone(), boot_secs + 8);
    m_vox.from = Some(alice2.clone());
    m_vox.voice = Some(TgVoice {
        file_id: "img-id".to_owned(),
        file_unique_id: "vx1".to_owned(),
        duration: 3,
        mime_type: Some("audio/ogg".to_owned()),
        file_size: Some(4),
    });
    let mut u_vox = empty_update(12);
    u_vox.message = Some(m_vox);
    let j_vox: Value = serde_json::from_slice(
        body.translate_update(&u_vox, None)
            .unwrap()
            .unwrap()
            .payload
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(j_vox["type"], "media");
    assert_eq!(j_vox["kind"], "voice");
    assert_eq!(j_vox["seconds"], 3);

    let mut m_aud = empty_msg(13, dm2, boot_secs + 9);
    m_aud.from = Some(alice2);
    m_aud.audio = Some(body_telegram::TgAudio {
        file_id: "img-id".to_owned(),
        file_unique_id: "au1".to_owned(),
        duration: 120,
        performer: None,
        title: None,
        file_name: Some("song.mp3".to_owned()),
        mime_type: Some("audio/mpeg".to_owned()),
        file_size: Some(4),
    });
    let mut u_aud = empty_update(13);
    u_aud.message = Some(m_aud);
    let j_aud: Value = serde_json::from_slice(
        body.translate_update(&u_aud, None)
            .unwrap()
            .unwrap()
            .payload
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(j_aud["type"], "media");
    assert_eq!(j_aud["kind"], "audio");
    assert_eq!(j_aud["seconds"], 120);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_updates_requests_all_required_allowed_updates() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = sock.read(&mut buf).await.unwrap();
        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
        let body = r#"{"ok":true,"result":[]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        req
    });

    let base = format!("http://{addr}");
    tokio::task::spawn_blocking(move || {
        let mut transport = LiveTelegramTransport::new(base, "TOKEN").unwrap();
        let updates = transport.get_updates(None, 1).unwrap();
        assert!(updates.is_empty());
    })
    .await
    .unwrap();

    let raw_req = server.await.unwrap();
    let (_, body_str) = raw_req.split_once("\r\n\r\n").unwrap();
    let parsed: Value = serde_json::from_str(body_str).unwrap();
    let allowed: Vec<&str> = parsed["allowed_updates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for required in [
        "message",
        "edited_message",
        "channel_post",
        "edited_channel_post",
        "callback_query",
        "message_reaction",
        "message_reaction_count",
        "poll_answer",
        "my_chat_member",
    ] {
        assert!(
            allowed.contains(&required),
            "missing '{required}' in allowed_updates: {allowed:?}"
        );
    }
}

mod shutdown_regression {
    use super::*;
    use std::io::{BufRead, BufReader, Write as _};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn spawn_live(base: &str, temp: &tempfile::TempDir) -> Child {
        Command::new(env!("CARGO_BIN_EXE_body-telegram"))
            .args(["--api-base", base, "--token-env", "TG_TEST_TOKEN"])
            .env("TG_TEST_TOKEN", "123:abc")
            .env("MONOHARNESS_PLUGIN_CONFIG", temp.path().join("tg.toml"))
            .env("MONOHARNESS_PLUGIN_STATE_DIR", temp.path().join("state"))
            .env_remove("MONOHARNESS_BODY_STATE_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn body-telegram")
    }

    fn discover_line(id: i64) -> String {
        serde_json::to_string(&Waist2Request::new(
            Some(monoharness_body_sdk::RpcId::Int(id)),
            Waist2Method::BodyDiscover,
            BodyDiscoverParams {
                headers: Waist2Headers::new(format!("d-{id}")),
                body_id: None,
            },
        ))
        .unwrap()
    }

    fn shutdown_line(id: i64) -> String {
        serde_json::to_string(&Waist2Request::new(
            Some(monoharness_body_sdk::RpcId::Int(id)),
            Waist2Method::BodyShutdown,
            monoharness_body_sdk::BodyShutdownParams {
                headers: Waist2Headers::new(format!("s-{id}")),
                body_id: BodyId::new("body-telegram"),
                reason: Some("test stop".to_owned()),
            },
        ))
        .unwrap()
    }

    fn spawn_stdout_reader(stdout: std::process::ChildStdout) -> mpsc::Receiver<Value> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(val) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(val);
                }
            }
        });
        rx
    }

    fn wait_for_response_id(rx: &mpsc::Receiver<Value>, id: i64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for response id={id}");
            let msg = rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("stdout closed before response id={id}"));
            if msg["id"] == json!(id) {
                return msg;
            }
        }
    }

    fn wait_exit_within(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("body-telegram did not exit by itself within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn percept_payload_contains(msg: &Value, needle: &str) -> bool {
        if msg["method"] != "percept/emit" {
            return false;
        }
        let payload = &msg["params"]["payload"];
        if let Some(s) = payload.as_str() {
            return s.contains(needle);
        }
        if let Some(arr) = payload.as_array() {
            let bytes: Vec<u8> = arr
                .iter()
                .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect();
            return String::from_utf8_lossy(&bytes).contains(needle);
        }
        false
    }

    fn wait_for_get_updates(seen: &SeenRequests, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if seen
                .lock()
                .unwrap()
                .iter()
                .any(|(p, _)| p.ends_with("/getUpdates"))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("fake telegram never saw /getUpdates within {timeout:?}");
    }

    fn run_held_get_updates_shutdown(close_stdin: bool) {
        let (base, seen) = fake_telegram_with_body(|path, _, _| {
            if path.ends_with("/getMe") {
                Some((
                    200,
                    json!({ "ok": true, "result": { "id": 7, "is_bot": true, "first_name": "Bot", "username": "bot" } }).to_string(),
                ))
            } else {
                // Held for 30 s inside fake_telegram_with_body.
                None
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let mut child = spawn_live(&base, &temp);
        let mut stdin = child.stdin.take().unwrap();
        let rx = spawn_stdout_reader(child.stdout.take().unwrap());

        writeln!(stdin, "{}", discover_line(1)).unwrap();
        stdin.flush().unwrap();
        let disc = wait_for_response_id(&rx, 1, Duration::from_secs(5));
        assert!(disc["error"].is_null(), "discover error: {disc}");

        wait_for_get_updates(&seen, Duration::from_secs(5));

        let stop_started = Instant::now();
        writeln!(stdin, "{}", shutdown_line(2)).unwrap();
        stdin.flush().unwrap();
        let _kept_stdin = if close_stdin {
            drop(stdin);
            None
        } else {
            Some(stdin)
        };

        let resp = wait_for_response_id(&rx, 2, Duration::from_secs(1));
        assert!(resp["error"].is_null(), "shutdown error: {resp}");
        assert_eq!(resp["result"]["accepted"], json!(true));

        let remaining = Duration::from_secs(1).saturating_sub(stop_started.elapsed());
        let status = wait_exit_within(&mut child, remaining);
        assert!(status.success(), "expected exit 0, got {status}");
    }

    #[test]
    fn stops_within_1s_with_stdin_closed_while_get_updates_held() {
        run_held_get_updates_shutdown(true);
    }

    #[test]
    fn stops_within_1s_with_stdin_open_while_get_updates_held() {
        run_held_get_updates_shutdown(false);
    }

    #[test]
    fn message_before_shutdown_not_taken_is_handed_over_after_restart_once() {
        let confirmed = Arc::new(AtomicBool::new(false));
        let confirmed_bg = Arc::clone(&confirmed);
        let offsets = Arc::new(Mutex::new(Vec::<Option<i64>>::new()));
        let offsets_bg = Arc::clone(&offsets);

        let (base, _seen) = fake_telegram_with_body(move |path, body, _| {
            if path.ends_with("/getMe") {
                return Some((
                    200,
                    json!({ "ok": true, "result": { "id": 7, "is_bot": true, "first_name": "Bot", "username": "bot" } }).to_string(),
                ));
            }
            let asked: Value = serde_json::from_slice(body).unwrap_or_default();
            let offset = asked["offset"].as_i64();
            offsets_bg.lock().unwrap().push(offset);
            if offset.is_some_and(|o| o > 42) {
                confirmed_bg.store(true, Ordering::SeqCst);
            }
            if !confirmed_bg.load(Ordering::SeqCst) {
                let alice = json!({ "id": 42, "is_bot": false, "first_name": "Alice" });
                let result = json!([{
                    "update_id": 42,
                    "message": {
                        "message_id": 10,
                        "from": alice,
                        "text": "hello before stop",
                        "chat": { "id": 42, "type": "private", "first_name": "Alice" },
                        "date": 4_000_000_000_i64,
                    }
                }]);
                Some((200, json!({ "ok": true, "result": result }).to_string()))
            } else {
                std::thread::sleep(Duration::from_millis(50));
                Some((200, json!({ "ok": true, "result": [] }).to_string()))
            }
        });

        let temp = tempfile::tempdir().unwrap();

        // Run 1: message arrives, is emitted, NOT accepted before body/shutdown + stdin close.
        let mut child1 = spawn_live(&base, &temp);
        let mut stdin1 = child1.stdin.take().unwrap();
        let rx1 = spawn_stdout_reader(child1.stdout.take().unwrap());

        writeln!(stdin1, "{}", discover_line(1)).unwrap();
        stdin1.flush().unwrap();
        let disc1 = wait_for_response_id(&rx1, 1, Duration::from_secs(5));
        assert!(disc1["error"].is_null(), "discover 1 error: {disc1}");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_first = false;
        while Instant::now() < deadline {
            if let Ok(msg) = rx1.recv_timeout(Duration::from_millis(100))
                && percept_payload_contains(&msg, "hello before stop")
            {
                saw_first = true;
                break;
            }
        }
        assert!(saw_first, "run 1 did not emit 'hello before stop'");

        // Shut down without replying to percept/emit.
        let stop1 = Instant::now();
        writeln!(stdin1, "{}", shutdown_line(2)).unwrap();
        stdin1.flush().unwrap();
        drop(stdin1);
        let resp1 = wait_for_response_id(&rx1, 2, Duration::from_secs(1));
        assert!(resp1["error"].is_null(), "shutdown 1 error: {resp1}");
        let status1 = wait_exit_within(
            &mut child1,
            Duration::from_secs(1).saturating_sub(stop1.elapsed()),
        );
        assert!(status1.success(), "run 1 expected exit 0, got {status1}");
        assert!(
            !confirmed.load(Ordering::SeqCst),
            "offset must not advance past unaccepted update 42; saw offsets {:?}",
            *offsets.lock().unwrap()
        );

        // Run 2: restart; update 42 must be handed over again and, once accepted, exactly once.
        let mut child2 = spawn_live(&base, &temp);
        let mut stdin2 = child2.stdin.take().unwrap();
        let rx2 = spawn_stdout_reader(child2.stdout.take().unwrap());

        writeln!(stdin2, "{}", discover_line(1)).unwrap();
        stdin2.flush().unwrap();
        let disc2 = wait_for_response_id(&rx2, 1, Duration::from_secs(5));
        assert!(disc2["error"].is_null(), "discover 2 error: {disc2}");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut replayed_id = None;
        while Instant::now() < deadline {
            if let Ok(msg) = rx2.recv_timeout(Duration::from_millis(100))
                && percept_payload_contains(&msg, "hello before stop")
            {
                replayed_id = Some(msg["id"].clone());
                break;
            }
        }
        let replayed_id = replayed_id.expect("run 2 must replay 'hello before stop'");
        let ack = json!({
            "jsonrpc": "2.0",
            "id": replayed_id,
            "result": { "accepted": true },
        });
        writeln!(stdin2, "{ack}").unwrap();
        stdin2.flush().unwrap();

        let confirm_deadline = Instant::now() + Duration::from_secs(5);
        while !confirmed.load(Ordering::SeqCst) && Instant::now() < confirm_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            confirmed.load(Ordering::SeqCst),
            "offset must advance past update 42 after gateway accepts it; saw offsets {:?}",
            *offsets.lock().unwrap()
        );

        let dup_deadline = Instant::now() + Duration::from_millis(400);
        while Instant::now() < dup_deadline {
            if let Ok(msg) = rx2.recv_timeout(Duration::from_millis(50)) {
                assert_ne!(
                    msg["method"], "percept/emit",
                    "accepted message must not be handed over twice: {msg}"
                );
            }
        }

        let stop2 = Instant::now();
        writeln!(stdin2, "{}", shutdown_line(2)).unwrap();
        stdin2.flush().unwrap();
        drop(stdin2);
        let resp2 = wait_for_response_id(&rx2, 2, Duration::from_secs(1));
        assert!(resp2["error"].is_null(), "shutdown 2 error: {resp2}");
        let status2 = wait_exit_within(
            &mut child2,
            Duration::from_secs(1).saturating_sub(stop2.elapsed()),
        );
        assert!(status2.success(), "run 2 expected exit 0, got {status2}");
    }
}
