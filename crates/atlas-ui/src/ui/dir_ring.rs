//! Folder preview "ring": the real thumbnails (images, videos) of a folder's
//! files orbiting on a carousel. Drag it sideways to turn it: the ring tracks the movement directly, and on
//! release it carries the throw's momentum and settles on a card, so one always
//! sits in front. Hovering leans the ring toward the pointer, and near either
//! edge keeps it turning that way: cards flow in from the side the pointer is on.
//!
//! The ring owns its animation state in its own `Entity`: `request_animation_frame`
//! notifies the view being painted, so a per-frame spin only re-renders this
//! view and never `App` or the panes (see `palette_host.rs`).

use atlas_model::clamp::ClampLenient;
use gpui::prelude::*;
use gpui::ColorExt as _;
use gpui::{
    canvas, div, fill, hsla, point, px, size, Bounds, BoxShadow, ContentMask, Context, Corners,
    CursorStyle, Entity, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    RenderImage, Window,
};
use gpui_component::ActiveTheme;
use std::collections::{HashMap, VecDeque};
use std::f32::consts::{PI, TAU};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WIDTH: f32 = 236.;
const HEIGHT: f32 = 236.;
/// Box each picture is fitted into; cards behind shrink toward `BACK_SCALE` of it.
const BOX_W: f32 = 130.;
const BOX_H: f32 = 178.;
const BACK_SCALE: f32 = 0.42;
/// Horizontal orbit radius and how far the front card sits below the back ones.
const RADIUS_X: f32 = 104.;
const DEPTH_DROP: f32 = 18.;
/// Cards whose depth (cos of their angle) is below this are behind the ring and
/// not drawn at all; the ring only shows its front arc.
const FRONT_CUTOFF: f32 = -0.2;
/// Rotation (in cards) over which two overlapping cards crossfade their
/// stacking order instead of swapping it in one frame.
const SWAP_BLEND: f32 = 0.4;
/// Fraction of the cursor's movement the front card follows while dragging;
/// 1.0 keeps it under the cursor, lower turns the ring more slowly.
const DRAG_GAIN: f32 = 0.5;
/// Lean (rad) with the pointer on the ring's very edge; the cards on the
/// pointer's side turn toward the front.
const LEAN_MAX: f32 = 0.22;
/// Rate (1/s) of the motion that carries the ring onto its card after release.
/// It is critically damped: from rest it eases in, a throw keeps its speed and
/// slows down smoothly, and it never bounces past the card. Lower is slower and
/// softer. A throw at speed `v` picks a card about `v / GLIDE` ahead.
const GLIDE: f32 = 3.;
/// A throw lands at most this many cards past the one in front at release.
const MAX_FLING_CARDS: f32 = 2.;
/// Top spin speed (rad/s), for throws and while gliding.
const MAX_SPEED: f32 = 8.;
/// Holding still this long before releasing throws nothing.
const FLING_STALE: Duration = Duration::from_millis(60);
/// Release velocity is measured over this much of the latest movement, so one
/// jittery last event doesn't decide the throw.
const VELOCITY_WINDOW: Duration = Duration::from_millis(100);
/// Natural rate (1/s) of the hover lean's critically damped spring: it starts
/// and stops smoothly instead of jumping toward the pointer.
const LEAN_RATE: f32 = 9.;
/// Pointer offset from the centre (as a fraction of half the width) where hover
/// turning starts; inside it the ring only leans.
const DRIFT_DEAD_ZONE: f32 = 0.65;
/// Hover turning speed, in cards per second, with the pointer on the very edge.
const DRIFT_SPEED: f32 = 3.;
/// After a drag, hover turning waits until the ring has covered this much of
/// the way to the card it settles on.
const DRIFT_AFTER_THROW: f32 = 0.95;
/// Rate (1/s) at which hover turning eases toward its speed.
const DRIFT_RATE: f32 = 6.;
/// Cards in a full turn. Fewer spread around the whole ring; more keep this
/// spacing and the ring pages through them.
const SLOTS: usize = 7;
/// Cards on each side of the front that can be on screen.
const SHOWN: i64 = 3;
/// Cards past those fetched ahead, so a throw doesn't land on placeholders.
const PREFETCH: i64 = 4;

pub(crate) enum RingCardContent {
    Ready(Arc<RenderImage>),
    Loading,
    Missing,
}

pub(crate) trait RingSource {
    fn len(&self) -> usize;
    fn card(&self, index: usize, cx: &mut gpui::App) -> RingCardContent;
}

/// No cards, until the inspector hands the ring a source.
struct Empty;

impl RingSource for Empty {
    fn len(&self) -> usize {
        0
    }

    fn card(&self, _: usize, _: &mut gpui::App) -> RingCardContent {
        RingCardContent::Missing
    }
}

struct Drag {
    start_x: f32,
    start_angle: f32,
}

pub(crate) struct DirRing {
    key: PathBuf,
    source: Box<dyn RingSource>,
    angle: f32,
    velocity: f32,
    /// Card the ring settles on, in card steps (its angle is `rest * step`).
    rest: f32,
    /// Extra angle from hovering, sprung toward `pointer * LEAN_MAX`.
    lean: f32,
    lean_velocity: f32,
    /// Recent (time, angle) while the ring is moved directly, for the throw.
    samples: VecDeque<(Instant, f32)>,
    /// Layout px per unzoomed px (zoom), from the last prepaint.
    unit: f32,
    /// Pointer offset in `[-1, 1]` from the ring's centre while hovering.
    pointer: Option<f32>,
    drag: Option<Drag>,
    /// Hover turning the ring; it settles on a card once the pointer stops it.
    drifting: bool,
    /// Distance (rad) a released drag had left to its card; hover turning
    /// waits until `DRIFT_AFTER_THROW` of it is covered.
    throw_left: Option<f32>,
    bounds: Option<Bounds<Pixels>>,
    last_frame: Option<Instant>,
}

impl DirRing {
    pub(crate) fn new() -> Self {
        Self {
            key: PathBuf::new(),
            source: Box::new(Empty),
            angle: 0.,
            velocity: 0.,
            rest: 0.,
            lean: 0.,
            lean_velocity: 0.,
            samples: VecDeque::new(),
            unit: 1.,
            pointer: None,
            drag: None,
            drifting: false,
            throw_left: None,
            bounds: None,
            last_frame: None,
        }
    }

    /// Replace the cards; a different folder restarts the ring at its first card.
    pub(crate) fn set_source(&mut self, key: &PathBuf, source: impl RingSource + 'static) {
        if self.key != *key {
            self.key = key.clone();
            self.angle = 0.;
            self.velocity = 0.;
            self.rest = 0.;
            self.drag = None;
            self.drifting = false;
            self.throw_left = None;
        }
        self.source = Box::new(source);
    }

    fn step_angle(&self) -> f32 {
        TAU / self.source.len().clamp(1, SLOTS) as f32
    }

    /// Cards within `reach` of the one in front at `angle`.
    /// Half a turn either way at most, so a short list never yields the same card twice.
    fn near(&self, angle: f32, reach: i64) -> impl Iterator<Item = (usize, f32)> {
        let n = self.source.len() as i64;
        let step = self.step_angle();
        let front = (-angle / step).round() as i64;

        (-reach..=reach).filter_map(move |r| {
            let theta = angle + step * (front + r) as f32;
            (n > 0 && theta.abs() < PI).then(|| ((front + r).rem_euclid(n) as usize, theta))
        })
    }

    fn angle_per_px(&self) -> f32 {
        DRAG_GAIN / (RADIUS_X * self.unit)
    }

    fn hover(&mut self, x: f32) {
        let Some(bounds) = self.bounds else { return };

        let half = WIDTH * self.unit * 0.5;
        let center = f32::from(bounds.center().x);

        self.pointer = Some(((x - center) / half).clamp(-1., 1.));
    }

    /// Speed (rad/s) to turn the ring at while the pointer hovers near an edge.
    fn drift_speed(&self) -> Option<f32> {
        let x = self.pointer.filter(|_| self.drag.is_none())?;
        let t = ((x.abs() - DRIFT_DEAD_ZONE) / (1. - DRIFT_DEAD_ZONE)).clamp(0., 1.);
        if t <= 0. {
            return None;
        }

        // Pointer on the left turns the ring so cards move left to right
        let ease = t * t * (3. - 2. * t);
        Some(-x.signum() * ease * DRIFT_SPEED * self.step_angle())
    }

    /// Record where the ring is now, keeps only the latest `VELOCITY_WINDOW`.
    fn track(&mut self, now: Instant) {
        self.samples.push_back((now, self.angle));
        while self
            .samples
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > VELOCITY_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    /// Speed of the recent direct movement, zero once it has gone still.
    fn tracked_velocity(&self, now: Instant) -> f32 {
        let (Some(&(t0, a0)), Some(&(t1, a1))) = (self.samples.front(), self.samples.back()) else {
            return 0.;
        };

        let span = t1.duration_since(t0).as_secs_f32();

        if now.duration_since(t1) > FLING_STALE || span < 0.008 {
            return 0.;
        }

        ((a1 - a0) / span).clamp_lenient(-MAX_SPEED, MAX_SPEED)
    }

    fn grab(&mut self, now: Instant) {
        self.velocity = 0.;
        self.drifting = false;
        self.samples.clear();
        self.track(now);
    }

    fn release(&mut self, velocity: f32) {
        self.velocity = velocity;
        self.samples.clear();

        let step = self.step_angle();
        let here = self.angle / step;
        let throw = (velocity / GLIDE / step).clamp_lenient(-MAX_FLING_CARDS, MAX_FLING_CARDS);

        self.rest = (here + throw).round();
        self.last_frame = None;
    }

    fn begin_drag(&mut self, x: f32, now: Instant) {
        self.drag = Some(Drag {
            start_x: x,
            start_angle: self.angle,
        });
        self.grab(now);
    }

    fn drag_to(&mut self, x: f32, now: Instant) {
        let per_px = self.angle_per_px();
        let Some(drag) = self.drag.as_ref() else {
            return;
        };
        self.angle = drag.start_angle + (x - drag.start_x) * per_px;
        self.track(now);
    }

    fn end_drag(&mut self, now: Instant) {
        if self.drag.take().is_some() {
            self.release(self.tracked_velocity(now));
            self.throw_left = Some((self.rest * self.step_angle() - self.angle).abs());
        }
    }

    /// Advance the animation by the time since the last frame; returns whether
    /// another frame is needed.
    fn step(&mut self) -> bool {
        let now = Instant::now();
        // First frame after idle has no previous timestamp: assume one 60 Hz tick so
        // the ring starts moving instead of parking with dt = 0.
        let dt = self
            .last_frame
            .map_or(1. / 60., |t| now.duration_since(t).as_secs_f32())
            .clamp_lenient(1. / 240., 0.05);
        let more = self.advance(dt);
        self.last_frame = more.then_some(now);
        more
    }

    fn advance(&mut self, dt: f32) -> bool {
        if self.source.len() < 2 {
            self.angle = 0.;
            self.velocity = 0.;
            self.rest = 0.;
            self.lean = 0.;
            self.lean_velocity = 0.;
            return false;
        }

        let lean_target = match (&self.drag, self.pointer) {
            // Pointer on the right brings the right-hand cards toward the front
            (None, Some(x)) => -x * LEAN_MAX,
            _ => 0.,
        };

        let lean_accel =
            LEAN_RATE * LEAN_RATE * (lean_target - self.lean) - 2. * LEAN_RATE * self.lean_velocity;

        self.lean_velocity += lean_accel * dt;
        self.lean += self.lean_velocity * dt;

        let leaning = (lean_target - self.lean).abs() > 0.001 || self.lean_velocity.abs() > 0.01;
        if !leaning {
            self.lean = lean_target;
            self.lean_velocity = 0.;
        }

        if self.drag.is_some() {
            // The angle follows the pointer directly
            return leaning;
        }

        // Let a throw mostly land before hovering takes over
        if let Some(left) = self.throw_left {
            let landing = self.rest * self.step_angle();
            if (landing - self.angle).abs() <= left * (1. - DRIFT_AFTER_THROW) {
                self.throw_left = None;
            }
        }

        if let Some(speed) = self.drift_speed().filter(|_| self.throw_left.is_none()) {
            // Turn smoothly toward the hover speed
            let ease = 1. - (-DRIFT_RATE * dt).exp();
            self.velocity += (speed - self.velocity) * ease;
            self.angle += self.velocity * dt;
            self.drifting = true;
            return true;
        }

        if self.drifting {
            // Carry the drift's speed into settling on a card, like a throw
            self.drifting = false;
            self.release(self.velocity);
        }

        let target = self.rest * self.step_angle();
        let accel = GLIDE * GLIDE * (target - self.angle) - 2. * GLIDE * self.velocity;

        self.velocity = (self.velocity + accel * dt).clamp_lenient(-MAX_SPEED, MAX_SPEED);
        self.angle += self.velocity * dt;

        let settled = (target - self.angle).abs() < 0.002 && self.velocity.abs() < 0.02;
        if settled {
            self.angle = target;
            self.velocity = 0.;
        }

        leaning || !settled
    }
}

impl Render for DirRing {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.step() {
            window.request_animation_frame();
        }
        let this = cx.entity();
        let angle = self.angle + self.lean;
        let step = self.step_angle();
        let placeholder = cx.theme().muted_foreground;

        // Fetch ahead of the shown cards too, so they're ready by the time they turn in
        let mut textures = HashMap::new();
        let mut loading = false;
        let near: Vec<(usize, f32)> = self.near(angle, SHOWN + PREFETCH).collect();

        for &(i, _) in &near {
            match self.source.card(i, cx) {
                RingCardContent::Ready(texture) => {
                    textures.insert(i, texture);
                }
                RingCardContent::Loading => loading = true,
                RingCardContent::Missing => {}
            }
        }

        if loading {
            window.request_animation_frame();
        }

        let mut cards: Vec<(f32, [f32; 4], f32, Option<Arc<RenderImage>>)> = near
            .into_iter()
            .filter_map(|(i, theta)| {
                let depth = theta.cos();
                if depth < FRONT_CUTOFF {
                    return None;
                }
                let near = (depth + 1.) * 0.5;
                // Fade in over the first stretch of the front arc.
                let edge_fade = ((depth - FRONT_CUTOFF) / 0.45).clamp(0., 1.);
                let scale = BACK_SCALE + (1. - BACK_SCALE) * near;
                let texture = textures.get(&i).cloned();

                // A card without a picture yet is a 4:3 placeholder
                let (nw, nh) = texture.as_ref().map_or((4., 3.), |texture| {
                    let natural = texture.size(0);
                    (
                        i32::from(natural.width).max(1) as f32,
                        i32::from(natural.height).max(1) as f32,
                    )
                });

                let fit = (BOX_W / nw).min(BOX_H / nh) * scale;
                let (w, h) = (nw * fit, nh * fit);

                let x = WIDTH * 0.5 + theta.sin() * RADIUS_X - w * 0.5;
                let y = HEIGHT * 0.5 + (depth - 0.3) * DEPTH_DROP - h * 0.5;

                let opacity = (0.3 + 0.7 * near * near) * edge_fade;

                Some((theta.abs(), [x, y, w, h], opacity, texture))
            })
            .collect();

        // Back to front.
        cards.sort_by(|a, b| b.0.total_cmp(&a.0));
        let swap_width = SWAP_BLEND * step;

        div()
            .id("dir-ring")
            .relative()
            .flex_shrink_0()
            .w_full()
            .h(crate::ui::rem_px(HEIGHT))
            .cursor(if self.drag.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            })
            .child(
                canvas(
                    {
                        let this = this.clone();
                        move |bounds, window, cx| {
                            let unit = f32::from(window.rem_size()) / crate::ui::BASE_PX;

                            this.update(cx, |ring: &mut DirRing, _| {
                                ring.bounds = Some(bounds);
                                ring.unit = unit;
                            });
                        }
                    },
                    move |bounds, _, window, cx| {
                        let unit = f32::from(window.rem_size()) / crate::ui::BASE_PX;

                        let shadows = [
                            BoxShadow::new(px(0.), px(4.), hsla(0., 0., 0., 0.1))
                                .blur_radius(px(6.))
                                .spread_radius(px(-1.)),
                            BoxShadow::new(px(0.), px(2.), hsla(0., 0., 0., 0.1))
                                .blur_radius(px(4.))
                                .spread_radius(px(-2.)),
                        ];

                        let origin =
                            point(bounds.center().x - px(WIDTH * unit * 0.5), bounds.origin.y);

                        let rects: Vec<Bounds<Pixels>> = cards
                            .iter()
                            .map(|(_, [x, y, w, h], _, _)| {
                                Bounds::new(
                                    origin + point(px(x * unit), px(y * unit)),
                                    size(px(w * unit), px(h * unit)),
                                )
                            })
                            .collect();

                        for (i, (from_front, _, opacity, texture)) in cards.iter().enumerate() {
                            window.with_element_opacity(Some(*opacity), |window| {
                                window.paint_drop_shadows(rects[i], Corners::all(px(8.)), &shadows);
                                paint_card(window, rects[i], texture, placeholder, cx);
                            });

                            let Some(back) = i.checked_sub(1) else {
                                continue;
                            };

                            let mix = swap_mix(cards[back].0 - from_front, swap_width);
                            let overlap = rects[back].intersect(&rects[i]);

                            if mix <= 0.001
                                || overlap.size.width <= px(0.)
                                || overlap.size.height <= px(0.)
                            {
                                continue;
                            }

                            let mask = ContentMask {
                                bounds: overlap,
                                fade_out: Default::default(),
                            };

                            window.with_content_mask(Some(mask), |window| {
                                window.with_element_opacity(Some(cards[back].2 * mix), |window| {
                                    let texture = &cards[back].3;
                                    paint_card(window, rects[back], texture, placeholder, cx);
                                });
                            });
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.begin_drag(f32::from(event.position.x), Instant::now());
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.hover(f32::from(event.position.x));
                cx.notify();
            }))
            // Dragging keeps working when the cursor leaves the ring
            .on_mouse_move_all({
                let this = this.clone();
                move |event: &MouseMoveEvent, phase, _, _, cx| {
                    if phase != gpui::DispatchPhase::Bubble {
                        return;
                    }

                    this.update(cx, |ring, cx| {
                        if ring.drag.is_some() {
                            ring.drag_to(f32::from(event.position.x), Instant::now());
                            cx.notify();
                        }
                    });
                }
            })
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    this.end_drag(Instant::now());
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    this.end_drag(Instant::now());
                    cx.notify();
                }),
            )
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered {
                    this.pointer = None;
                    cx.notify();
                }
            }))
    }
}

/// A card's picture, or while it loads an image
/// glyph in the middle, scaled with the card.
fn paint_card(
    window: &mut Window,
    rect: Bounds<Pixels>,
    texture: &Option<Arc<RenderImage>>,
    tint: Hsla,
    cx: &gpui::App,
) {
    if let Some(texture) = texture {
        let _ = window.paint_image_subpixel(rect, texture.clone());
        return;
    }

    // A light tint with a faint outline, so the card's bounds read on any background
    let card = fill(rect, tint.opacity(0.12))
        .corner_radii(Corners::all(px(8.)))
        .border_widths(px(1.))
        .border_color(tint.opacity(0.28));

    window.paint_quad(card);

    let side = rect.size.width.min(rect.size.height) * 0.3;
    let glyph = Bounds::new(rect.center() - point(side, side) * 0.5, size(side, side));
    let path = crate::ui::icons::AtlasIcon::Image.path();

    let _ = window.paint_svg(glyph, path.into(), None, Default::default(), tint, cx);
}

/// How much of the back card to show over the front one where they overlap,
/// given how much further from the front the back card is `gap` in radians,
/// easing to none once the gap reaches `width`.
fn swap_mix(gap: f32, width: f32) -> f32 {
    let t = (gap / width.max(f32::EPSILON)).clamp(0., 1.);
    0.5 * (1. - t * t * (3. - 2. * t))
}

/// Convenience for the inspector: build the entity once, keep it afterwards.
pub(crate) fn ensure(slot: &mut Option<Entity<DirRing>>, cx: &mut gpui::App) -> Entity<DirRing> {
    slot.get_or_insert_with(|| cx.new(|_| DirRing::new()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_release_settles_on_the_nearest_card() {
        struct Six;

        impl RingSource for Six {
            fn len(&self) -> usize {
                6
            }

            fn card(&self, _: usize, _: &mut gpui::App) -> RingCardContent {
                RingCardContent::Loading
            }
        }

        let mut ring = DirRing::new();
        ring.set_source(&PathBuf::from("/x"), Six);

        let step = ring.step_angle();
        let t = Instant::now();

        // Drag a little past halfway to the next card, hold still, then let go.
        ring.begin_drag(0., t);
        ring.drag_to(
            0.6 * step * RADIUS_X / DRAG_GAIN,
            t + Duration::from_millis(16),
        );
        ring.end_drag(t + Duration::from_millis(500));

        while ring.advance(1. / 60.) {
            assert!(
                ring.angle <= step + 1e-4,
                "overshot the card: {}",
                ring.angle
            );
        }

        assert_eq!(ring.angle, step);
    }

    #[test]
    fn hovering_the_left_edge_turns_the_ring_and_leaving_settles_it() {
        struct Six;

        impl RingSource for Six {
            fn len(&self) -> usize {
                6
            }

            fn card(&self, _: usize, _: &mut gpui::App) -> RingCardContent {
                RingCardContent::Loading
            }
        }

        let mut ring = DirRing::new();
        ring.set_source(&PathBuf::from("/x"), Six);

        // Near the centre it only leans
        ring.pointer = Some(-0.2);
        for _ in 0..60 {
            ring.advance(1. / 60.);
        }
        assert_eq!(ring.angle, 0.);

        // On the left edge it keeps turning, cards moving left to right
        ring.pointer = Some(-1.);
        for _ in 0..120 {
            ring.advance(1. / 60.);
        }
        assert!(
            ring.angle > ring.step_angle(),
            "barely turned: {}",
            ring.angle
        );

        // Leaving settles it on a card
        ring.pointer = None;
        while ring.advance(1. / 60.) {}
        let cards = ring.angle / ring.step_angle();
        assert!(
            (cards - cards.round()).abs() < 1e-3,
            "between cards: {cards}"
        );
    }

    #[test]
    fn hover_turning_waits_for_a_throw_to_land() {
        struct Six;

        impl RingSource for Six {
            fn len(&self) -> usize {
                6
            }

            fn card(&self, _: usize, _: &mut gpui::App) -> RingCardContent {
                RingCardContent::Loading
            }
        }

        let mut ring = DirRing::new();
        ring.set_source(&PathBuf::from("/x"), Six);
        let step = ring.step_angle();
        let t = Instant::now();

        // Drag most of the way to the next card and let go with the pointer on
        // the right edge, which on its own would turn the ring the other way
        ring.begin_drag(0., t);
        ring.drag_to(
            0.6 * step * RADIUS_X / DRAG_GAIN,
            t + Duration::from_millis(16),
        );
        ring.end_drag(t + Duration::from_millis(500));
        ring.pointer = Some(1.);

        let left = step - ring.angle;
        let mut closest = left;
        for _ in 0..240 {
            ring.advance(1. / 60.);
            if ring.drifting {
                break;
            }
            closest = closest.min((step - ring.angle).abs());
        }

        assert!(ring.drifting, "never started hover turning");
        assert!(
            closest <= left * (1. - DRIFT_AFTER_THROW) + 1e-4,
            "started early: {closest}"
        );
    }
}
