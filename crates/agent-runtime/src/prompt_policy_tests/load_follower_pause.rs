//! Exercises slow history-following views through the real prompt actor and ACP transport.

use super::{AgentInput, Fixture, completion, opened, prompt, run_case};
use agent_client_protocol_schema::v1::{SessionNotification, SessionUpdate, StopReason};
use ora_contracts::{LoadSessionEvent, LoadSessionRequest, PromptSessionEvent};
use pretty_assertions::assert_eq;
use serde_json::json;

const ID: &str = "follower-pause";
const HISTORY_TURNS: usize = 280;
const IPC_WINDOW: usize = 512;
const LIVE_UPDATES: usize = 300;

/// Supplies an ACP message update and waits for the owning stream to observe that exact update.
async fn publish(
    fixture: &Fixture,
    owner: &mut crate::SessionEventStream<PromptSessionEvent>,
    text: &str,
) -> SessionUpdate {
    let update: SessionUpdate = serde_json::from_value(json!({
        "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text }
    }))
    .unwrap();
    fixture
        .agent
        .send(AgentInput::Update(SessionNotification::new(
            ID,
            update.clone(),
        )))
        .unwrap();
    match owner.recv().await.unwrap().unwrap() {
        PromptSessionEvent::SessionUpdate {
            update: received, ..
        } => assert_eq!(&received, &update),
        other => panic!("expected owner's live update, got {other:?}"),
    }
    update
}

/// A replay stalled behind a full Desktop window can overflow one follower without stopping
/// the owner or a fast follower. A fresh load can recover the durably recorded answer.
#[test]
fn slow_history_follower_overflows_in_isolation_and_reloads_the_completed_turn() {
    run_case(async {
        let mut fixture = Fixture::new().await;
        fixture.add_session(ID);
        for _ in 0..HISTORY_TURNS {
            let mut seed = opened(fixture.manager.prompt_session(prompt(ID)).await.unwrap()).await;
            assert_eq!(fixture.next_frame().await["method"], "session/prompt");
            publish(&fixture, &mut seed, "history").await;
            fixture
                .agent
                .send(AgentInput::Finish(ID.to_owned(), StopReason::EndTurn))
                .unwrap();
            assert_eq!(completion(&mut seed).await, StopReason::EndTurn);
        }

        let mut owner = opened(
            fixture
                .manager
                .prompt_session_with_inactivity_policy(
                    prompt(ID),
                    ora_domain::PromptInactivityPolicy::Wait,
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(fixture.next_frame().await["method"], "session/prompt");
        let load = || LoadSessionRequest {
            session_id: ID.to_owned(),
        };
        let mut paused = fixture.manager.load_session(load()).await.unwrap();
        let mut closing = fixture.manager.load_session(load()).await.unwrap();
        let mut fast = fixture.manager.load_session(load()).await.unwrap();
        for follower in [&mut paused, &mut closing] {
            for _ in 0..IPC_WINDOW {
                let event = follower.recv().await.unwrap().unwrap();
                assert!(!matches!(event, LoadSessionEvent::TurnStarted { .. }));
            }
        }
        loop {
            if matches!(
                fast.recv().await.unwrap().unwrap(),
                LoadSessionEvent::TurnStarted { .. }
            ) {
                break;
            }
        }

        let mut expected_text = String::new();
        for index in 0..LIVE_UPDATES {
            let text = format!("<{index:03}>");
            expected_text.push_str(&text);
            let update = publish(&fixture, &mut owner, &text).await;
            assert_eq!(
                fast.recv().await.unwrap().unwrap(),
                LoadSessionEvent::session_update(update)
            );
            if index == 15 {
                closing.cancel_and_wait().await.unwrap();
                assert!(closing.recv().await.is_none());
                assert!(
                    fixture.frames.try_recv().is_err(),
                    "closing a follower cancelled the owner"
                );
            }
        }
        let mut remaining_prefix = 0;
        let error = loop {
            match paused
                .recv()
                .await
                .expect("overflow is an explicit terminal error")
            {
                Ok(LoadSessionEvent::TurnStarted { .. }) => {}
                Ok(
                    LoadSessionEvent::SessionUpdate {
                        recorded_at: Some(_),
                        ..
                    }
                    | LoadSessionEvent::TurnEnded {
                        recorded_at: Some(_),
                        ..
                    },
                ) => remaining_prefix += 1,
                Ok(event) => panic!("unexpected event on overflowed view: {event:?}"),
                Err(error) => break error,
            }
        };
        assert!(
            remaining_prefix > 256,
            "the replay was long enough to block live relay delivery"
        );
        assert_eq!(
            error.to_string(),
            "session load follower fell behind the active prompt"
        );
        paused.cancel_and_wait().await.unwrap();

        let mut resumed = fixture.manager.load_session(load()).await.unwrap();
        let mut recovered_text = None;
        loop {
            let event = resumed.recv().await.unwrap().unwrap();
            if matches!(event, LoadSessionEvent::TurnStarted { .. }) {
                break;
            }
            if let Some(text) = agent_text(event) {
                recovered_text = Some(text);
            }
        }
        assert_eq!(recovered_text.as_deref(), Some(expected_text.as_str()));
        let update = publish(&fixture, &mut owner, "<tail>").await;
        expected_text.push_str("<tail>");
        let next_event = LoadSessionEvent::session_update(update);
        for follower in [&mut fast, &mut resumed] {
            assert_eq!(follower.recv().await.unwrap().unwrap(), next_event);
        }
        fixture
            .agent
            .send(AgentInput::Finish(ID.to_owned(), StopReason::EndTurn))
            .unwrap();
        assert_eq!(completion(&mut owner).await, StopReason::EndTurn);
        for follower in [&mut fast, &mut resumed] {
            assert_eq!(
                follower.recv().await.unwrap().unwrap(),
                LoadSessionEvent::turn_ended(StopReason::EndTurn)
            );
            assert_eq!(
                follower.recv().await.unwrap().unwrap(),
                LoadSessionEvent::Completed
            );
        }

        let mut reloaded = fixture.manager.load_session(load()).await.unwrap();
        let mut last_text = None;
        let mut finished = false;
        while let Some(event) = reloaded.recv().await {
            let event = event.unwrap();
            finished |= matches!(event, LoadSessionEvent::Completed);
            if let Some(text) = agent_text(event) {
                last_text = Some(text);
            }
        }
        assert_eq!(last_text, Some(expected_text));
        assert!(finished);
        fixture.shutdown().await;
    });
}

/// Extracts either a replayed or a pending text record without depending on its sequence metadata.
fn agent_text(event: LoadSessionEvent) -> Option<String> {
    let LoadSessionEvent::SessionUpdate {
        update: SessionUpdate::AgentMessageChunk(chunk),
        ..
    } = event
    else {
        return None;
    };
    match chunk.content {
        agent_client_protocol_schema::v1::ContentBlock::Text(text) => Some(text.text),
        _ => None,
    }
}
