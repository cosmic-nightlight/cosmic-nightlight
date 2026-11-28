// SPDX-License-Identifier: MPL-2.0

//! Putting a toggle back when its apply doesn't land.
//!
//! A toggle stores its override straight away and applies it in the
//! background, and when the apply fails (the password prompt dismissed, most
//! often) the window puts the override back. Clicks don't wait for each other,
//! though. A second click while the first apply is still out, behind an open
//! password prompt say, is a second toggle in flight, and the override to put
//! back is then not simply the one each toggle found.
//!
//! Say the tint is off and the user turns it on, then off again while the
//! prompt for the first is up, then cancels the prompt. Both applies fail: the
//! first was refused, and the second is answered by that same refusal. Each
//! putting back what it found left the toggle on, the value the second click
//! found, over a screen that never changed.
//!
//! So [`Toggles`] treats the clicks made while any apply is out as one burst.
//! Once every apply in it has answered, the burst is put back only if its last
//! click failed, and what it is put back to is the last override known to have
//! reached the screen: the one from before the burst, or the latest a click in
//! it applied.
//!
//! "Last" means last clicked, not last to answer. Each answer comes back as a
//! task of its own, and several can be ready at once when one refusal answers
//! a whole queue, so they may arrive in any order. Every click gets a number,
//! and the numbers decide.

use crate::config::Override;

/// Identifies one click, in the order they were made.
pub type Click = u64;

/// The toggles one window has in flight.
#[derive(Debug, Default)]
pub struct Toggles {
    /// The number the next click gets.
    next: Click,
    /// Clicks whose apply hasn't answered yet.
    in_flight: u32,
    /// The last override known to describe the screen, and the click that put
    /// it there. Set when a burst starts, from what the burst's first click
    /// found, and moved on by each later click in it that lands.
    landed: Option<(Click, Override)>,
    /// Whether the burst's last click has answered that it failed.
    last_failed: bool,
}

impl Toggles {
    /// A click is about to replace `current` and queue its apply. Returns its
    /// number, which its answer must quote.
    pub fn started(&mut self, current: Override) -> Click {
        let click = self.next;
        self.next += 1;
        if self.in_flight == 0 {
            self.landed = Some((click, current));
            self.last_failed = false;
        }
        self.in_flight += 1;
        click
    }

    /// The apply for `click`, which stored `wrote`, has answered. `landed` is
    /// `None` when it never ran because a newer request took its place, which
    /// says nothing about the screen either way.
    ///
    /// Returns the override to put back, if any.
    pub fn finished(
        &mut self,
        click: Click,
        wrote: Override,
        landed: Option<bool>,
    ) -> Option<Override> {
        self.in_flight = self.in_flight.saturating_sub(1);
        if landed == Some(true) && self.landed.is_none_or(|(at, _)| click >= at) {
            self.landed = Some((click, wrote));
        }
        if click + 1 == self.next {
            self.last_failed = landed == Some(false);
        }
        if self.in_flight > 0 {
            return None;
        }
        let (_, known) = self.landed.take()?;
        std::mem::take(&mut self.last_failed).then_some(known)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lone_failure_puts_back_what_it_found() {
        let mut toggles = Toggles::default();
        let on = toggles.started(Override::Auto);
        assert_eq!(
            toggles.finished(on, Override::On, Some(false)),
            Some(Override::Auto)
        );
    }

    #[test]
    fn a_lone_success_puts_nothing_back() {
        let mut toggles = Toggles::default();
        let on = toggles.started(Override::Auto);
        assert_eq!(toggles.finished(on, Override::On, Some(true)), None);
    }

    /// The case from the module docs: on, then off during the prompt, then the
    /// prompt cancelled. The toggle must end up off, as the screen is.
    #[test]
    fn a_refused_burst_puts_back_what_was_there_before_it() {
        let mut toggles = Toggles::default();
        let on = toggles.started(Override::Auto);
        let off = toggles.started(Override::On);
        assert_eq!(toggles.finished(on, Override::On, Some(false)), None);
        assert_eq!(
            toggles.finished(off, Override::Auto, Some(false)),
            Some(Override::Auto)
        );
    }

    /// The first prompt answered and the second cancelled. The screen shows the
    /// first toggle's change, so that is what the toggle goes back to.
    #[test]
    fn a_failure_after_a_success_puts_back_the_success() {
        let mut toggles = Toggles::default();
        let on = toggles.started(Override::Auto);
        let off = toggles.started(Override::On);
        assert_eq!(toggles.finished(on, Override::On, Some(true)), None);
        assert_eq!(
            toggles.finished(off, Override::Auto, Some(false)),
            Some(Override::On)
        );
    }

    /// An apply that never ran showed nothing, so it moves nothing on.
    #[test]
    fn a_superseded_apply_is_not_taken_as_landed() {
        let mut toggles = Toggles::default();
        let on = toggles.started(Override::Auto);
        let off = toggles.started(Override::On);
        let again = toggles.started(Override::Auto);
        assert_eq!(toggles.finished(off, Override::Auto, None), None);
        assert_eq!(toggles.finished(on, Override::On, Some(false)), None);
        assert_eq!(
            toggles.finished(again, Override::On, Some(false)),
            Some(Override::Auto)
        );
    }

    /// One refusal answers a whole queue at once, so the answers can arrive in
    /// any order. The last click's failure still decides, even when a
    /// superseded click is the last to report.
    #[test]
    fn answers_arriving_out_of_order_still_put_the_burst_back() {
        let mut toggles = Toggles::default();
        let on = toggles.started(Override::Auto);
        let off = toggles.started(Override::On);
        let again = toggles.started(Override::Auto);
        assert_eq!(toggles.finished(on, Override::On, Some(false)), None);
        assert_eq!(toggles.finished(again, Override::On, Some(false)), None);
        assert_eq!(
            toggles.finished(off, Override::Auto, None),
            Some(Override::Auto)
        );
    }

    /// A later click's landing wins over an earlier one's, whichever reports
    /// first.
    #[test]
    fn the_latest_landing_is_what_goes_back() {
        let mut toggles = Toggles::default();
        let on = toggles.started(Override::Auto);
        let off = toggles.started(Override::On);
        let again = toggles.started(Override::Auto);
        assert_eq!(toggles.finished(off, Override::Auto, Some(true)), None);
        assert_eq!(toggles.finished(on, Override::On, Some(true)), None);
        assert_eq!(
            toggles.finished(again, Override::On, Some(false)),
            Some(Override::Auto)
        );
    }

    /// Once a burst is over, the next one starts from what is stored then.
    #[test]
    fn each_burst_starts_afresh() {
        let mut toggles = Toggles::default();
        let on = toggles.started(Override::Auto);
        assert_eq!(toggles.finished(on, Override::On, Some(true)), None);
        let off = toggles.started(Override::On);
        assert_eq!(
            toggles.finished(off, Override::Off, Some(false)),
            Some(Override::On)
        );
    }
}
