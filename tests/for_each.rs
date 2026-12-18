//! `ForEach` on a running store: actions and effects of the elements of a
//! collection, and what happens when an element goes while its effects are
//! still in flight.
//!
//! Everything here goes through the public API only.

use std::collections::BTreeMap;
use std::time::Duration;

use tca::{AnyActionSender, Effect, ForEach, Reducer, ReducerExt, Store, case};
use tokio::sync::mpsc;

const PATIENCE: Duration = Duration::from_secs(2);

type RowId = u32;

#[derive(Default, Debug)]
struct Row {
    progress: u32,
    downloads_started: u32,
}

#[derive(Debug)]
enum RowAction {
    /// Starts a download that reports to this row until it is cancelled.
    Download,
    Progress(u32),
    CancelDownload,
    DeleteTapped,
    Delegated(Delegated),
}

#[derive(Debug)]
enum Delegated {
    Deleted,
}

/// An id per row: the same child runs for every row, so an id without the
/// row in it would be shared by all of them.
#[derive(Hash, PartialEq, Eq)]
struct DownloadOf(RowId);

/// Hands the test the sender of each download a row starts, so the test
/// decides when it reports.
struct RowFeature {
    downloads: mpsc::UnboundedSender<(RowId, AnyActionSender<RowAction>)>,
}

/// The row's id, as the row knows it: kept in its state by the parent.
#[derive(Default, Debug)]
struct Identified {
    id: RowId,
    row: Row,
}

impl Reducer for RowFeature {
    type State = Identified;
    type Action = RowAction;

    fn reduce(&self, state: &mut Identified, action: RowAction) -> Effect<RowAction> {
        match action {
            RowAction::Download => {
                state.row.downloads_started += 1;
                let downloads = self.downloads.clone();
                let id = state.id;
                Effect::run(move |send| async move {
                    let _ = downloads.send((id, send));
                    std::future::pending::<()>().await;
                })
                .cancellable(DownloadOf(id))
            }
            RowAction::Progress(to) => {
                state.row.progress = to;
                Effect::none()
            }
            RowAction::CancelDownload => Effect::cancel(DownloadOf(state.id)),
            RowAction::DeleteTapped => Effect::send(RowAction::Delegated(Delegated::Deleted)),
            RowAction::Delegated(_) => Effect::none(),
        }
    }
}

#[derive(Default, Debug)]
struct State {
    rows: BTreeMap<RowId, Identified>,
    deleted: Vec<RowId>,
}

#[derive(Debug)]
enum Action {
    Row(RowId, RowAction),
}

struct Feature {
    row: RowFeature,
}

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        ForEach::new(
            |state: &mut State, id: &RowId| state.rows.get_mut(id),
            case!(Action::Row(id, action)),
            &self.row,
        )
        .on_delegate(
            case!(RowAction::Delegated),
            |state: &mut State, id, delegated| match delegated {
                Delegated::Deleted => {
                    state.rows.remove(&id);
                    state.deleted.push(id);
                    // The row is gone; what it had in flight goes with it.
                    Effect::cancel(DownloadOf(id))
                }
            },
        )
        .or_else(|_: &mut State, action| match action {
            Action::Row(..) => unreachable!("claimed by the rows"),
        })
        .reduce(state, action)
    }
}

struct Fixture {
    store: Store<State, Action>,
    downloads: mpsc::UnboundedReceiver<(RowId, AnyActionSender<RowAction>)>,
}

fn fixture(rows: impl IntoIterator<Item = RowId>) -> Fixture {
    let (started, downloads) = mpsc::unbounded_channel();
    let state = State {
        rows: rows
            .into_iter()
            .map(|id| {
                (
                    id,
                    Identified {
                        id,
                        row: Row::default(),
                    },
                )
            })
            .collect(),
        deleted: Vec::new(),
    };
    Fixture {
        store: Store::new(
            Feature {
                row: RowFeature { downloads: started },
            },
            state,
        ),
        downloads,
    }
}

impl Fixture {
    async fn settles(&self, done: impl Fn(&State) -> bool) -> bool {
        let mut changes = self.store.observe();
        let settled = async {
            loop {
                if done(&self.store.state()) {
                    return true;
                }
                if changes.changed().await.is_err() {
                    return done(&self.store.state());
                }
            }
        };
        tokio::time::timeout(PATIENCE, settled)
            .await
            .unwrap_or(false)
    }

    /// The sender of the next download to be started, and the row it is for.
    async fn download(&mut self) -> (RowId, AnyActionSender<RowAction>) {
        tokio::time::timeout(PATIENCE, self.downloads.recv())
            .await
            .expect("no download was started")
            .expect("the feature is alive")
    }

    /// A store for one row, as a view would derive it.
    fn row(&self, id: RowId) -> Store<Identified, RowAction> {
        self.store.scope(
            move |state: &State| &state.rows[&id],
            move |action| Action::Row(id, action),
        )
    }
}

#[tokio::test]
async fn what_a_rows_effect_sends_reaches_that_row() {
    let mut fixture = fixture([1, 2, 3]);
    fixture.store.send(Action::Row(2, RowAction::Download));
    let (row, download) = fixture.download().await;
    assert_eq!(row, 2);

    download.send(RowAction::Progress(40));

    assert!(fixture.settles(|s| s.rows[&2].row.progress == 40).await);
    let state = fixture.store.state();
    assert_eq!(state.rows[&1].row.progress, 0);
    assert_eq!(state.rows[&3].row.progress, 0);
}

#[tokio::test]
async fn a_store_scoped_to_a_row_sends_as_that_row() {
    let mut fixture = fixture([1, 2]);
    let second = fixture.row(2);

    second.send(RowAction::Download);
    let (row, download) = fixture.download().await;
    download.send(RowAction::Progress(7));

    assert_eq!(row, 2);
    assert!(fixture.settles(|s| s.rows[&2].row.progress == 7).await);
    assert_eq!(second.state().row.progress, 7);
}

/// The id carries the row, so cancelling one row's download leaves the
/// others running.
#[tokio::test]
async fn rows_cancel_their_own_effects_and_not_each_others() {
    let mut fixture = fixture([1, 2]);
    fixture.store.send(Action::Row(1, RowAction::Download));
    let (_, first) = fixture.download().await;
    fixture.store.send(Action::Row(2, RowAction::Download));
    let (_, second) = fixture.download().await;

    fixture
        .store
        .send(Action::Row(1, RowAction::CancelDownload));
    first.send(RowAction::Progress(50));
    second.send(RowAction::Progress(60));

    assert!(fixture.settles(|s| s.rows[&2].row.progress == 60).await);
    assert_eq!(
        fixture.store.state().rows[&1].row.progress,
        0,
        "heard from a download that was cancelled"
    );
}

/// The row asks, the parent removes it and ends its download, all in the
/// one action.
#[tokio::test]
async fn deleting_a_row_ends_its_effects() {
    let mut fixture = fixture([1, 2]);
    fixture.store.send(Action::Row(1, RowAction::Download));
    let (_, download) = fixture.download().await;

    fixture.store.send(Action::Row(1, RowAction::DeleteTapped));
    assert!(fixture.settles(|s| s.deleted == [1]).await);
    assert!(!fixture.store.state().rows.contains_key(&1));

    // Sent after the cancel: dropped by the sender, and never reduced.
    download.send(RowAction::Progress(99));
    fixture.store.send(Action::Row(2, RowAction::Progress(1)));
    assert!(fixture.settles(|s| s.rows[&2].row.progress == 1).await);
}

/// An action already on its way to a row that has since gone is dropped.
/// It is not an error: it lost a race.
#[tokio::test]
async fn an_action_for_a_row_that_has_gone_is_dropped() {
    let fixture = fixture([1, 2]);

    fixture
        .store
        .send(Action::Row(1, RowAction::Delegated(Delegated::Deleted)));
    fixture.store.send(Action::Row(1, RowAction::Progress(5)));
    fixture.store.send(Action::Row(2, RowAction::Progress(5)));

    assert!(fixture.settles(|s| s.rows[&2].row.progress == 5).await);
    assert_eq!(fixture.store.state().deleted, [1]);
}

/// Each row's effects are mapped with that row's id, however many are
/// started in one go.
#[tokio::test]
async fn many_rows_at_once_each_hear_from_their_own_effect() {
    let ids: Vec<RowId> = (0..200).collect();
    let mut fixture = fixture(ids.clone());
    for id in &ids {
        fixture.store.send(Action::Row(*id, RowAction::Download));
    }

    for _ in &ids {
        let (id, download) = fixture.download().await;
        download.send(RowAction::Progress(id + 1000));
    }

    assert!(
        fixture
            .settles(|s| s.rows.values().all(|row| row.row.progress == row.id + 1000))
            .await
    );
}
