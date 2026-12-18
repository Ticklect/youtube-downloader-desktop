use slint::{Model, VecModel};
use std::fmt::Write;

pub(crate) const FLAKES: usize = 44;
pub(crate) const CELLS: usize = 56;
pub(crate) const INTERVAL_MS: u64 = 50;
const CLEAR: u32 = 198;
const END: u32 = 420;
const FLOOR: f32 = 40.0;
// Logical pixels. Slint derives sprite height and anchors from the SVG dimensions.
pub(crate) const PLOUGH_WIDTH: f32 = 196.0;
const EXIT_MARGIN: f32 = 6.0;

pub(crate) struct Winter {
    frame: u32,
    flakes: [crate::SnowFlake; FLAKES],
    bank: [f32; CELLS],
    carry: f32,
    compacted: [f32; CELLS],
    exported: f32,
    cursor: usize,
    width: f32,
    pub(crate) digger: f32,
    pub(crate) path: slint::SharedString,
}

impl Winter {
    pub(crate) fn new() -> Self {
        let mut state = Self {
            frame: 0,
            flakes: std::array::from_fn(|i| crate::SnowFlake {
                x: ((i * 173 % 997) as f32) / 997.0,
                y: -((i * 143 % 991) as f32) / 991.0,
                radius: 1.4 + (i % 7) as f32 * 0.63,
                alpha: 0.32 + ((i * 31 % 53) as f32) / 100.0,
            }),
            bank: [0.0; CELLS],
            carry: 0.0,
            compacted: [0.0; CELLS],
            exported: 0.0,
            cursor: CELLS,
            width: 1180.0,
            digger: 1.04,
            path: slint::SharedString::default(),
        };
        state.update_path();
        state
    }

    fn deposit(&mut self, x: f32, amount: f32) {
        let pos = x.clamp(0.0, 1.0) * (CELLS - 1) as f32;
        let c = pos.floor() as usize;
        for (j, h) in self
            .bank
            .iter_mut()
            .enumerate()
            .skip(c.saturating_sub(2))
            .take(6)
        {
            let w = (1.0 - (j as f32 - pos).abs() / 2.6).max(0.0);
            let compression = 1.0 - (*h / 44.0).clamp(0.0, 0.62);
            *h += amount * w * compression;
        }
    }

    fn height_at(&self, i: usize) -> f32 {
        self.bank[i] + self.compacted[i]
    }

    fn push(&mut self, blade: f32) {
        while self.cursor > 0 && (self.cursor - 1) as f32 / (CELLS - 1) as f32 >= blade {
            self.cursor -= 1;
            let loose = std::mem::take(&mut self.bank[self.cursor])
                + std::mem::take(&mut self.compacted[self.cursor]);
            // The edge compresses a thin film into the lane. An angled
            // moldboard discharges a small part of its moving load to
            // the near shoulder (same x in this side-view projection).
            let streak = loose * (0.055 + (self.cursor % 5) as f32 * 0.004);
            self.carry += loose - streak;
            let shed = (self.carry * 0.024).min(loose * 0.18);
            self.carry -= shed;
            self.compacted[self.cursor] += streak + shed;
        }
        // Discharge only when the leading edge has physically left the viewport.
        if blade < -0.08 {
            self.exported += std::mem::take(&mut self.carry);
        }
    }

    fn update_path(&mut self) {
        let height = |i: usize| {
            let x = i as f32 / (CELLS - 1) as f32;
            let distance = self.digger - x;
            let ridge = if (0.0..=0.105).contains(&distance) {
                let d = distance / 0.105;
                let scale = (0.27 + 7.8 * d) * (1.0 - d).powi(4);
                (self.carry * 0.17).min(36.0) * scale
            } else {
                0.0
            };
            FLOOR - (self.height_at(i) + ridge).min(38.0)
        };
        let mut path = String::with_capacity(1800);
        let _ = write!(path, "M 0 {:.2}", height(0));
        for j in 1..CELLS {
            let x = j as f32 * self.width / (CELLS - 1) as f32;
            let prev = (j - 1) as f32 * self.width / (CELLS - 1) as f32;
            let mid = (x + prev) * 0.5;
            let _ = write!(
                path,
                " C {mid:.2} {:.2} {mid:.2} {:.2} {x:.2} {:.2}",
                height(j - 1),
                height(j),
                height(j)
            );
        }
        let _ = write!(path, " L {:.2} 40 L 0 40 Z", self.width);
        self.path = path.into();
    }

    pub(crate) fn step(&mut self, width: f32, height: f32) {
        self.frame += 1;
        if self.frame == END {
            let compressed = self.compacted;
            *self = Self::new();
            self.compacted = compressed;
            self.update_path();
            return;
        }
        let breeze = (self.frame as f32 * 0.046).sin() * 0.0014 + 0.0009;
        let mut deposits = [(0.0, 0.0); FLAKES];
        let mut dirty = (self.width - width).abs() > 0.01;
        self.width = width.max(1.0);
        for (i, (f, impact)) in self.flakes.iter_mut().zip(&mut deposits).enumerate() {
            f.y += 0.012 + f.radius * 0.0029;
            f.x = (f.x + 1.0 + breeze + ((self.frame as f32 * 0.083 + i as f32).sin() * 0.0019))
                .fract();
            let local = ((f.x * (CELLS - 1) as f32).round() as usize).min(CELLS - 1);
            if f.y >= 1.0 - (self.bank[local] + self.compacted[local] + f.radius) / height.max(1.0)
            {
                if self.frame < CLEAR {
                    *impact = (f.x, f.radius * 0.75);
                }
                f.y = -0.015 - ((i * 13 % 22) as f32) / 100.0;
            }
            if self.frame >= CLEAR {
                f.alpha = (f.alpha - 0.009).max(0.0);
            }
        }
        for (x, amount) in deposits {
            if amount > 0.0 {
                self.deposit(x, amount);
                dirty = true;
            }
        }
        if self.frame >= CLEAR {
            let progress = ((self.frame - CLEAR) as f32 / 212.0).min(1.0);
            let exit = 0.22_f32.max((PLOUGH_WIDTH + EXIT_MARGIN) / self.width);
            self.digger = 1.04 - (1.04 + exit) * progress;
            self.push(self.digger);
            dirty = true;
        }
        if dirty {
            self.update_path();
        }
    }

    pub(crate) fn spray(&self) -> f32 {
        if self.frame < CLEAR || self.carry <= 0.0 {
            return 0.0;
        }
        (self.carry / 30.0).min(1.0) * (0.7 + (self.frame as f32 * 0.71).sin() * 0.3)
    }

    pub(crate) fn sync(&self, flakes: &VecModel<crate::SnowFlake>) {
        for (i, f) in self.flakes.iter().enumerate() {
            if flakes
                .row_data(i)
                .is_none_or(|old| old.alpha > 0.0 || f.alpha > 0.0)
            {
                flakes.set_row_data(i, f.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plough_clears_viewport_before_cycle_resets_at_multiple_window_sizes() {
        for width in [720.0, 880.0, 1180.0] {
            let mut snow = Winter::new();
            for _ in 0..415 {
                snow.step(width, 532.0);
            }
            assert!(snow.digger * width + PLOUGH_WIDTH <= -EXIT_MARGIN + 0.001);
            assert_eq!(snow.carry, 0.0);
            assert!(snow.compacted.iter().any(|&depth| depth > 0.1));
        }
    }

    #[test]
    fn deposit_is_local_and_compacts() {
        let mut snow = Winter::new();
        snow.deposit(0.52, 3.0);
        let before = snow.bank[29];
        assert!(before > 0.0);
        assert_eq!(snow.bank[0], 0.0);
        snow.deposit(0.52, 3.0);
        assert!(snow.bank[29] > before && snow.bank[29] < before * 2.0);
    }

    #[test]
    fn blade_only_cuts_on_contact_and_leaves_a_compacted_windrow() {
        let mut snow = Winter::new();
        snow.bank = [10.0; CELLS];
        snow.push(0.7);
        let cut = snow.cursor;
        assert!(
            snow.height_at(cut) > 0.1,
            "the blade must leave compacted snow, not a blank slab"
        );
        assert_eq!(snow.height_at(cut - 1), 10.0);
        assert!(snow.carry > 20.0);
        let total = |snow: &Winter| {
            snow.bank.iter().sum::<f32>()
                + snow.compacted.iter().sum::<f32>()
                + snow.carry
                + snow.exported
        };
        assert!((total(&snow) - CELLS as f32 * 10.0).abs() < 0.01);
        let old_carry = snow.carry;
        snow.push(0.7);
        assert_eq!(snow.carry, old_carry);
        snow.push(0.23);
        assert_eq!(snow.bank[1], 10.0);
        assert!(snow.carry > old_carry);
        assert!((total(&snow) - CELLS as f32 * 10.0).abs() < 0.01);
        snow.push(-0.2);
        assert!(snow.exported > 400.0);
        assert_eq!(snow.bank, [0.0; CELLS]);
        assert_eq!(snow.carry, 0.0);
        assert!((total(&snow) - CELLS as f32 * 10.0).abs() < 0.01);
    }

    #[test]
    fn cycle_has_snow_and_a_clean_exit() {
        let mut snow = Winter::new();
        for _ in 0..CLEAR - 1 {
            snow.step(1180.0, 705.0);
        }
        assert!(snow.bank.iter().sum::<f32>() > 130.0);
        for _ in CLEAR - 1..415 {
            snow.step(1180.0, 705.0);
        }
        assert_eq!(snow.bank, [0.0; CELLS]);
        assert_eq!(snow.carry, 0.0);
        assert!(snow.digger < -0.15);
        assert!(snow.compacted.iter().filter(|&&x| x > 0.1).count() > 30);
        let before_reset = snow.compacted;
        for _ in 415..END {
            snow.step(1180.0, 705.0);
        }
        assert_eq!(snow.compacted, before_reset);
    }
}
