//! Where the pointer is on the other computer, and when it has been pushed home.

use super::*;
use crate::proto::{REL_X, REL_Y};

const CLICK: f64 = 120.0;
const WHEEL_UNITS: f64 = 15.0;
const INSET: i32 = 8;
const RETURN_WINDOW: f64 = 1.0;
const RETURN_PUSH: f64 = 16.0;

#[derive(Debug)]
pub(super) struct Away {
    pub(super) x: f64,
    pub(super) y: f64,
    layout: Layout,
    side: Side,
    push: f64,
    push_at: f64,
    walked: f64,
    returned_push: f64,
    born: f64,
    first_at: Option<f64>,
    last_at: f64,
    longest_gap: f64,
    moves: u32,
    rest: (f64, f64),
    wheel: [f64; 2],
}

impl Away {
    pub(super) fn new(side: Side, along: f64, layout: Layout, now: f64) -> Away {
        let (x, y) = layout.landing(side, along, INSET);
        Away { x, y, layout, side, push: 0.0, push_at: 0.0, walked: 0.0, returned_push: 0.0, born: now, first_at: None, last_at: now, longest_gap: 0.0, moves: 0, rest: (0.0, 0.0), wheel: [0.0; 2] }
    }

    fn home(&self) -> Side {
        self.side.opposite()
    }

    pub(super) fn step(&mut self, dx: f64, dy: f64, now: f64) -> (Vec<Event>, bool) {
        let (want_x, want_y) = (self.x + dx, self.y + dy);
        let (x, y) = self.layout.keep(want_x, want_y);
        let at_home_edge = self.layout.open_towards(self.home(), x, y);
        let (pressing, sent) = match self.side {
            Side::Right => ((x - want_x).max(0.0), (dx.max(x - self.x), dy)),
            Side::Left => ((want_x - x).max(0.0), (dx.min(x - self.x), dy)),
            Side::Bottom => ((y - want_y).max(0.0), (dx, dy.max(y - self.y))),
            Side::Top => ((want_y - y).max(0.0), (dx, dy.min(y - self.y))),
        };
        let (pressing, sent) = if at_home_edge { (pressing, sent) } else { (0.0, (dx, dy)) };
        self.walked += sent.0.hypot(sent.1);
        self.moves += 1;
        self.first_at.get_or_insert(now);
        self.longest_gap = self.longest_gap.max(now - self.last_at);
        self.last_at = now;
        self.x = x;
        self.y = y;
        let mut events = Vec::new();
        self.rest.0 += sent.0;
        self.rest.1 += sent.1;
        let (ix, iy) = (self.rest.0.round(), self.rest.1.round());
        self.rest.0 -= ix;
        self.rest.1 -= iy;
        if ix != 0.0 {
            events.push((EV_REL, REL_X, ix as i32));
        }
        if iy != 0.0 {
            events.push((EV_REL, REL_Y, iy as i32));
        }
        let along_home = match self.side {
            Side::Right | Side::Left => dy.abs(),
            Side::Top | Side::Bottom => dx.abs(),
        };
        if pressing > 0.0 && pressing >= along_home {
            if now - self.push_at > RETURN_WINDOW {
                self.push = 0.0;
            }
            self.push_at = now;
            self.push += pressing;
            if self.push >= RETURN_PUSH {
                self.returned_push = self.push;
                self.push = 0.0;
                return (events, true);
            }
        } else if !self.touching_home() {
            self.push = 0.0;
        }
        (events, false)
    }

    pub(super) fn report(&self) -> String {
        let first = self.first_at.map_or("never".to_string(), |t| format!("{:.0} ms", (t - self.born) * 1000.0));
        format!(
            "at ({:.0}, {:.0}), moved {:.0} points there in {} reports, first one {first} after landing, longest wait between reports {:.0} ms, push counted {:.0} of {RETURN_PUSH:.0}",
            self.x, self.y, self.walked, self.moves, self.longest_gap * 1000.0, self.returned_push
        )
    }

    fn touching_home(&self) -> bool {
        self.layout.open_towards(self.home(), self.x, self.y)
    }

    pub(super) fn along_home(&self) -> f64 {
        let (x0, y0, x1, y1) = self.layout.bounds();
        let frac = |v: f64, lo: i32, hi: i32| ((v - f64::from(lo)) / f64::from((hi - lo - 1).max(1))).clamp(0.0, 1.0);
        match self.side {
            Side::Left | Side::Right => frac(self.y, y0, y1),
            Side::Top | Side::Bottom => frac(self.x, x0, x1),
        }
    }

    pub(super) fn scroll(&mut self, axis: u32, value: f64, v120: i32) -> Option<Event> {
        let i = usize::from(axis == 1);
        self.wheel[i] += if v120 != 0 { f64::from(v120) } else { value / WHEEL_UNITS * CLICK };
        let clicks = (self.wheel[i] / CLICK).trunc();
        if clicks == 0.0 {
            return None;
        }
        self.wheel[i] -= clicks * CLICK;
        let clicks = clicks as i32;
        Some(if i == 1 { (EV_REL, REL_HWHEEL, clicks) } else { (EV_REL, REL_WHEEL, -clicks) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::greet::arrived;
    use crate::server::tests::shared;

    #[test]
    fn the_pointer_lands_just_inside_the_edge_facing_this_computer() {
        let one = Layout::single(1280, 720);
        let at = |side, along| {
            let a = Away::new(side, along, one.clone(), 0.0);
            (a.x as i32, a.y as i32)
        };
        assert_eq!(at(Side::Right, 0.5), (8, 360));
        assert_eq!(at(Side::Left, 0.0), (1271, 0));
        assert_eq!(at(Side::Bottom, 1.0), (1279, 8));
        assert_eq!(at(Side::Top, 0.25), (320, 711));
    }

    #[test]
    fn moves_are_sent_whole_and_a_nudge_home_comes_home() {
        let mut a = Away::new(Side::Right, 0.5, Layout::single(1280, 720), 0.0);
        let (sent, home) = a.step(10.4, -0.3, 0.0);
        assert_eq!((sent, home), (vec![(EV_REL, REL_X, 10)], false));
        let (sent, _) = a.step(0.2, -0.3, 0.01);
        assert_eq!(sent, vec![(EV_REL, REL_X, 1), (EV_REL, REL_Y, -1)]);
        let (sent, home) = a.step(-18.6, 0.0, 0.02);
        assert_eq!((sent, home), (vec![(EV_REL, REL_X, -19)], false));
        assert!(a.touching_home());
        assert_eq!(a.step(-10.0, 0.0, 0.03), (vec![], false));
        assert_eq!(a.step(-10.0, 1.0, 0.04), (vec![(EV_REL, REL_Y, 1)], true));
        assert!((a.along_home() - 360.4 / 719.0).abs() < 1e-9);
        let mut b = Away::new(Side::Right, 0.5, Layout::single(1280, 720), 0.0);
        assert!(b.step(-200.0, 0.0, 0.0).1);
    }

    #[test]
    fn sliding_along_the_edge_facing_home_never_comes_home() {
        let mut a = Away::new(Side::Bottom, 0.5, Layout::single(1280, 720), 0.0);
        a.step(0.0, -100.0, 0.0);
        for i in 0..100 {
            let drift = if i % 3 == 0 { -2.0 } else { 0.0 };
            assert!(!a.step(8.0, drift, 0.01 * f64::from(i)).1, "move {i}");
        }
        for i in 0..10 {
            assert!(!a.step(0.0, -10.0, 10.0 + 2.0 * f64::from(i)).1);
        }
    }

    #[test]
    fn the_report_says_how_long_the_first_move_took_and_the_longest_wait() {
        let mut a = Away::new(Side::Right, 0.5, Layout::single(1280, 720), 10.0);
        a.step(5.0, 0.0, 10.4);
        a.step(5.0, 0.0, 10.5);
        a.step(5.0, 0.0, 11.0);
        let r = a.report();
        assert!(r.contains("3 reports"), "{r}");
        assert!(r.contains("first one 400 ms after landing"), "{r}");
        assert!(r.contains("longest wait between reports 500 ms"), "{r}");
    }

    #[test]
    fn the_report_says_how_far_it_moved_and_the_push_that_sent_it_home() {
        let mut a = Away::new(Side::Right, 0.5, Layout::single(1280, 720), 0.0);
        a.step(30.0, 0.0, 0.0);
        a.step(0.0, 40.0, 0.1);
        assert!(a.report().contains("moved 70 points"), "{}", a.report());
        assert!(a.report().contains("push counted 0 of 16"), "{}", a.report());
        let mut at = 1.0;
        while !a.step(-6.0, 0.0, at).1 {
            at += 0.01;
        }
        assert!(a.report().contains("push counted 1"), "{}", a.report());
    }

    fn laptop() -> Layout {
        use crate::layout::Rect;
        Layout::new([Rect { x: 1290, y: 0, w: 1920, h: 1080 }, Rect { x: 3210, y: 0, w: 1289, h: 859 }])
    }

    #[test]
    fn small_moves_away_from_the_entry_edge_are_never_swallowed() {
        for side in [Side::Left, Side::Right] {
            let mut a = Away::new(side, 0.5, laptop(), 0.0);
            let inward = if side == Side::Left { -1.0 } else { 1.0 };
            let (mut sent_x, mut first) = (0, None);
            for i in 0..300 {
                let (events, home) = a.step(0.4 * inward, 0.1, 0.002 * f64::from(i));
                assert!(!home, "{side:?} step {i}");
                for e in events.iter().filter(|e| e.1 == REL_X) {
                    sent_x += e.2;
                    first.get_or_insert(i);
                }
            }
            assert!(first.is_some_and(|i| i <= 3), "{side:?} first move at step {first:?}");
            assert_eq!(sent_x, (120.0 * inward) as i32, "{side:?}");
        }
    }

    fn pushes_home(a: &mut Away, dx: f64, dy: f64) -> Option<usize> {
        (0..20).find(|i| a.step(dx, dy, 0.01 * *i as f64).1)
    }

    #[test]
    fn an_empty_margin_is_no_travel_going_in_and_none_coming_back() {
        let mut a = Away::new(Side::Right, 0.5, laptop(), 0.0);
        assert_eq!((a.x, a.y), (1298.0, 540.0));
        let (sent, home) = a.step(-5000.0, 0.0, 0.0);
        assert_eq!((a.x, home), (1290.0, true));
        assert_eq!(sent, vec![(EV_REL, REL_X, -8)]);
        let mut b = Away::new(Side::Right, 0.5, laptop(), 0.0);
        b.step(-20.0, 0.0, 0.0);
        assert!(b.touching_home());
        assert!(pushes_home(&mut b, -4.0, 0.0).is_some_and(|n| n <= 4));
    }

    #[test]
    fn scaled_screens_count_in_points_and_a_short_screen_is_left_by_its_own_edge() {
        let mut a = Away::new(Side::Left, 0.5, laptop(), 0.0);
        assert_eq!((a.x, a.y), (4490.0, 540.0));
        assert!(pushes_home(&mut a, 6.0, 0.0).is_some_and(|n| n <= 4));
        let mut b = Away::new(Side::Left, 0.5, laptop(), 0.0);
        for _ in 0..40 {
            b.step(-100.0, 0.0, 0.0);
        }
        assert_eq!(b.x, 1290.0);
        assert!(!b.step(60.0, 0.0, 1.0).1);
        let mut c = Away::new(Side::Left, 1.0, laptop(), 0.0);
        assert_eq!((c.x, c.y), (3201.0, 1079.0));
        assert!(pushes_home(&mut c, 6.0, 0.0).is_some_and(|n| n <= 4));
    }

    #[test]
    fn stacked_screens_come_in_at_the_top_or_bottom_and_leave_by_the_same_edge() {
        use crate::layout::Rect;
        let stacked = Layout::new([Rect { x: 0, y: 0, w: 1920, h: 1080 }, Rect { x: 0, y: 1080, w: 1280, h: 1024 }]);
        let mut below = Away::new(Side::Bottom, 0.5, stacked.clone(), 0.0);
        assert_eq!((below.x, below.y), (960.0, 8.0));
        assert!(pushes_home(&mut below, 0.0, -6.0).is_some_and(|n| n <= 4));
        let mut above = Away::new(Side::Top, 0.9, stacked.clone(), 0.0);
        assert_eq!((above.x, above.y), (1727.0, 1071.0));
        assert!(pushes_home(&mut above, 0.0, 6.0).is_some_and(|n| n <= 4));
        let mut mid = Away::new(Side::Bottom, 0.1, stacked, 0.0);
        for _ in 0..60 {
            assert!(!mid.step(0.0, 40.0, 0.0).1);
        }
        assert_eq!(mid.y, 2103.0);
    }

    #[test]
    fn a_screen_shorter_than_its_neighbour_does_not_end_the_push_early() {
        use crate::layout::Rect;
        let uneven = Layout::new([Rect { x: 0, y: 0, w: 1000, h: 800 }, Rect { x: 1000, y: 0, w: 1000, h: 500 }]);
        let mut a = Away::new(Side::Left, 0.0, uneven.clone(), 0.0);
        a.x = 990.0;
        a.y = 300.0;
        assert!(!a.step(20.0, 0.0, 0.0).1);
        assert_eq!(a.x, 1010.0);
        let mut b = Away::new(Side::Left, 0.0, uneven, 0.0);
        b.x = 990.0;
        b.y = 700.0;
        assert!(pushes_home(&mut b, 8.0, 0.0).is_some_and(|n| n <= 4));
    }

    #[test]
    fn a_pong_carries_the_screens_and_the_gap_is_kept() {
        let _home = crate::config::tests::TestHome::new();
        let (me, _) = shared(json!({}));
        let (link, _near) = crate::link::tests::pair();
        lock(&me.peers).push(Peer { id: "lap".into(), name: "Lap".into(), layout: Layout::single(1920, 1080), link: link.clone() });
        arrived(&me, "lap", &link, proto::PONG, proto::pong(&laptop())[5..].to_vec());
        assert_eq!(lock(&me.peers)[0].layout, laptop());
        let plain = serde_json::to_vec(&json!({"width": 1920, "height": 1080})).unwrap();
        assert_eq!(proto::pong_layout(&plain), Some(Layout::single(1920, 1080)));
    }
}
