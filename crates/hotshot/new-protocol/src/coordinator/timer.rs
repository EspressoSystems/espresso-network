use std::{
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use hotshot_types::data::ViewNumber;
use tokio::time::{Instant, Sleep, sleep};

pub struct Timer {
    sleep: Pin<Box<Sleep>>,
    view: ViewNumber,
    duration: Duration,
    done: bool,
}

impl Timer {
    pub fn new(d: Duration, v: ViewNumber) -> Self {
        Self {
            sleep: Box::pin(sleep(d)),
            view: v,
            duration: d,
            done: false,
        }
    }

    /// A timer for the same view that fires after one `divisor`th of this
    /// timer's duration.
    pub fn fraction(&self, divisor: u32) -> Self {
        Self::new(self.duration / divisor, self.view)
    }

    pub fn view(&self) -> ViewNumber {
        self.view
    }

    pub fn reset(&mut self) {
        self.done = false;
        self.sleep.as_mut().reset(Instant::now() + self.duration);
    }

    pub fn reset_with(&mut self, v: ViewNumber) {
        self.view = v;
        self.done = false;
        self.sleep.as_mut().reset(Instant::now() + self.duration);
    }
}

impl Future for Timer {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.done {
            return Poll::Pending;
        }
        ready!(self.sleep.as_mut().poll(cx));
        self.done = true;
        Poll::Ready(())
    }
}
