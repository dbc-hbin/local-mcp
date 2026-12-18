//! Routing and acknowledgement are shared by shell jobs and yielded cells.
//! The owner rechecks permissions and builds the payload at delivery time.
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub(crate) enum Event {
    Job(u64),
    Cell(String),
}

#[derive(Clone, Default)]
pub(crate) struct Destination {
    pub key: String,
    pub push: Option<mpsc::Sender<Event>>,
}

impl Destination {
    pub fn accepts(&self, owner: &Self) -> bool {
        self.key == owner.key
            && match (&self.push, &owner.push) {
                (Some(current), Some(original)) => {
                    original.same_channel(current) || original.is_closed()
                }
                (None, None) => true,
                _ => false,
            }
    }

    pub fn notify(&self, event: Event) {
        // Backpressure never stalls a worker: pending results also travel in replies.
        if let Some(push) = &self.push {
            let _ = push.try_send(event);
        }
    }
}

#[derive(Default, PartialEq)]
enum State {
    #[default]
    None,
    Pending,
    Sending,
}

#[derive(Clone, Default)]
pub(crate) struct Notice(Arc<Mutex<State>>);

impl Notice {
    pub fn pending(&self) -> bool {
        *self.0.lock().unwrap() == State::Pending
    }

    pub fn publish(&self) {
        *self.0.lock().unwrap() = State::Pending;
    }

    pub fn clear(&self) {
        *self.0.lock().unwrap() = State::None;
    }
}

// Dropping a cancelled or refused upload releases its claims. A simultaneous
// explicit wait may already have cleared one; never resurrect it.
#[derive(Default)]
pub(crate) struct Batch(Vec<Notice>);

impl Batch {
    pub fn claim(&mut self, notice: &Notice) -> bool {
        let mut state = notice.0.lock().unwrap();
        if *state != State::Pending {
            return false;
        }
        *state = State::Sending;
        self.0.push(notice.clone());
        true
    }

    pub fn delivered(mut self) {
        for notice in self.0.drain(..) {
            notice.clear();
        }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        for notice in &self.0 {
            let mut state = notice.0.lock().unwrap();
            if *state == State::Sending {
                *state = State::Pending;
            }
        }
    }
}
