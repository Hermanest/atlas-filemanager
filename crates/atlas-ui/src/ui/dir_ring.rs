//! Folder preview "ring": the real thumbnails (images, videos) of a folder's
//! files orbiting on a carousel. Drag it sideways to turn it: the ring tracks the movement directly, and on
//! release it carries the throw's momentum and settles on a card, so one always
//! sits in front. Hovering without dragging only leans the ring a little.
//!
//! The ring owns its animation state in its own `Entity`: `request_animation_frame`
//! notifies the view being painted, so a per-frame spin only re-renders this
//! view and never `App` or the panes (see `palette_host.rs`).

use atlas_model::clamp::ClampLenient;
use gpui::prelude::*;
use gpui::{
    canvas, div, hsla, point, px, size, Bounds, BoxShadow, ContentMask, Context, Corners,
    CursorStyle, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    RenderImage, Window,
};
use std::collections::VecDeque;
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

struct Drag {
    start_x: f32,
    start_angle: f32,
}

pub(crate) struct DirRing {
    key: PathBuf,
    items: Vec<Arc<RenderImage>>,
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
    bounds: Option<Bounds<Pixels>>,
    last_frame: Option<Instant>,
}

impl DirRing {
    pub(crate) fn new() -> Self {
        Self {
            key: PathBuf::new(),
            items: Vec::new(),
            angle: 0.,
            velocity: 0.,
            rest: 0.,
            lean: 0.,
            lean_velocity: 0.,
            samples: VecDeque::new(),
            unit: 1.,
            pointer: None,
            drag: None,
            bounds: None,
            last_frame: None,
        }
    }

    /// Replace the cards; a different folder restarts the ring at its first card.
    pub(crate) fn set_items(&mut self, key: &PathBuf, items: Vec<Arc<RenderImage>>) {
        if self.key != *key {
            self.key = key.clone();
            self.angle = 0.;
            self.velocity = 0.;
            self.rest = 0.;
            self.drag = None;
        }
        self.items = items;
    }

    fn step_angle(&self) -> f32 {
        TAU / self.items.len().max(1) as f32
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
        if self.items.len() < 2 {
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
        let n = self.items.len();
        let step = if n == 0 { 0. } else { TAU / n as f32 };

        let mut cards: Vec<(f32, [f32; 4], f32, Arc<RenderImage>)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, texture)| {
                let theta = angle + step * i as f32;
                let depth = theta.cos();
                if depth < FRONT_CUTOFF {
                    return None;
                }
                let near = (depth + 1.) * 0.5;
                // Fade in over the first stretch of the front arc.
                let edge_fade = ((depth - FRONT_CUTOFF) / 0.45).clamp(0., 1.);
                let scale = BACK_SCALE + (1. - BACK_SCALE) * near;
                let natural = texture.size(0);
                let (nw, nh) = (
                    i32::from(natural.width).max(1) as f32,
                    i32::from(natural.height).max(1) as f32,
                );

                let fit = (BOX_W / nw).min(BOX_H / nh) * scale;
                let (w, h) = (nw * fit, nh * fit);

                let x = WIDTH * 0.5 + theta.sin() * RADIUS_X - w * 0.5;
                let y = HEIGHT * 0.5 + (depth - 0.3) * DEPTH_DROP - h * 0.5;

                let opacity = (0.3 + 0.7 * near * near) * edge_fade;

                let from_front = (theta + PI).rem_euclid(TAU) - PI;
                Some((from_front.abs(), [x, y, w, h], opacity, texture.clone()))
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
                    move |bounds, _, window, _| {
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
                                let _ = window.paint_image_subpixel(rects[i], texture.clone());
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
                                    let _ = window
                                        .paint_image_subpixel(rects[back], cards[back].3.clone());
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
        let pixel = image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 255]));
        let texture = Arc::new(RenderImage::new(vec![image::Frame::new(pixel)]));

        let mut ring = DirRing::new();
        ring.set_items(&PathBuf::from("/x"), vec![texture; 6]);

        let step = ring.step_angle();
        let t = Instant::now();

        // Drag a little past halfway to the next card, hold still, then let go.
        ring.begin_drag(0., t);
        ring.drag_to(0.6 * step * RADIUS_X / DRAG_GAIN, t + Duration::from_millis(16));
        ring.end_drag(t + Duration::from_millis(500));

        while ring.advance(1. / 60.) {
            assert!(ring.angle <= step + 1e-4, "overshot the card: {}", ring.angle);
        }

        assert_eq!(ring.angle, step);
    }
}
