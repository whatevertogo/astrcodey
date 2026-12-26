use astrcode_core::types::SessionId;

use super::InMemoryEventStore;
use crate::{
    EventReader, SessionEventJournal, SessionPathResolver, SessionReader, SessionStore,
    StorageError,
    test_support::{started_event, user_event},
};

#[tokio::test]
async fn in_memory_store_enforces_creation_and_updates_projection_atomically() {
    let store = InMemoryEventStore::new();
    let session_id = SessionId::new("session-1");

    let started = store
        .create_session(started_event(&session_id))
        .await
        .unwrap();
    assert_eq!(started.seq, 0);
    assert!(matches!(
        store.create_session(started_event(&session_id)).await,
        Err(StorageError::AlreadyExists(_))
    ));

    let user = store
        .append_event(user_event(&session_id, "hello"))
        .await
        .unwrap();
    let model = store.session_read_model(&session_id).await.unwrap();
    assert_eq!(user.seq, 1);
    assert_eq!(model.stats.last_seq, 1);
    assert_eq!(model.model_context.messages.len(), 1);
    assert_eq!(model.system_prompt.combined_text(), "system");
    assert_eq!(
        store.latest_cursor(&session_id).await.unwrap(),
        Some("1".into())
    );
}

#[tokio::test]
async fn in_memory_batch_rejects_all_events_when_one_transition_is_invalid() {
    let store = InMemoryEventStore::new();
    let session_id = SessionId::new("session-1");
    store
        .create_session(started_event(&session_id))
        .await
        .unwrap();

    let error = store
        .append_events(vec![
            user_event(&session_id, "would otherwise be valid"),
            started_event(&session_id),
        ])
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::InvalidEvent(_)));
    assert_eq!(store.replay_events(&session_id).await.unwrap().len(), 1);
    assert_eq!(
        store
            .session_read_model(&session_id)
            .await
            .unwrap()
            .stats
            .last_seq,
        0
    );
}

#[tokio::test]
async fn in_memory_store_resolves_session_dirs_when_root_configured() {
    let session_id = SessionId::new("session-dir-1");
    let default_store = InMemoryEventStore::new();
    assert_eq!(
        default_store.session_store_dir(&session_id).await.unwrap(),
        None
    );
    assert_eq!(
        default_store
            .planned_session_store_dir(&session_id, "/ws", None, None)
            .await
            .unwrap(),
        None
    );

    let root = std::path::PathBuf::from("/tmp/astrcode-test-sessions");
    let store = InMemoryEventStore::with_session_root_dir(root.clone());
    assert_eq!(
        store
            .planned_session_store_dir(&session_id, "/ws", None, None)
            .await
            .unwrap(),
        Some(root.join(session_id.as_str()))
    );
    assert_eq!(store.session_store_dir(&session_id).await.unwrap(), None);

    store
        .create_session(started_event(&session_id))
        .await
        .unwrap();
    assert_eq!(
        store.session_store_dir(&session_id).await.unwrap(),
        Some(root.join(session_id.as_str()))
    );

    store.delete_session(&session_id).await.unwrap();
    assert_eq!(store.session_store_dir(&session_id).await.unwrap(), None);
}
