use crate::{model, uri::bytes, CapacityBlock, CapacityRect, CapacityView};
use slint::SharedString;
use std::collections::HashMap;
use wdeck_protocol::{Capacity, Field};

#[derive(Default)]
pub(crate) struct Layout {
    bounds: Option<(f32, f32)>,
    view: CapacityView,
    sizes: HashMap<usize, SharedString>,
}

impl Layout {
    pub(crate) fn update(
        &mut self,
        capacity: &Capacity,
        fields: &[Field],
        width: f32,
        height: f32,
        has_note: bool,
    ) -> CapacityView {
        let header = 72.;
        let note_height = if has_note { 28. } else { 0. };
        let gutter = 22.;
        let map_width = ((width - gutter) * 0.55).max(0.);
        let map_height = (height - header - note_height - 8.).max(0.);
        if self.bounds == Some((map_width, map_height)) {
            return self.view.clone();
        }
        self.bounds = Some((map_width, map_height));

        let field_by_key: HashMap<_, _> = fields
            .iter()
            .enumerate()
            .rev()
            .map(|(i, f)| (f.key.as_str(), (i, f)))
            .collect();
        self.sizes.clear();
        let mut items = Vec::new();
        for item in &capacity.items {
            let Some(&(row, field)) = field_by_key.get(item.key.as_str()) else {
                continue;
            };
            if self.sizes.contains_key(&row) {
                continue;
            }
            let size: SharedString = bytes(item.bytes).into();
            self.sizes.insert(row, size.clone());
            if item.bytes > 0 {
                items.push((item, row, field, size));
            }
        }
        items.sort_by_key(|(item, ..)| std::cmp::Reverse(item.bytes));
        let rects = rectangles(
            items.iter().map(|(item, ..)| item.bytes),
            map_width,
            map_height,
        );
        let blocks = items
            .into_iter()
            .zip(rects)
            .enumerate()
            .filter_map(|(i, ((item, row, field, size), rect))| {
                // Omit regions too small to display. Their area is still
                // included in the split and their rows remain in the list.
                let width = rect.width * map_width;
                let height = rect.height * map_height;
                if width <= 3. || height <= 3. {
                    return None;
                }
                let parts = if width > 64. && height > 44. {
                    let mut weights: Vec<_> =
                        item.children.iter().copied().filter(|n| *n > 0).collect();
                    weights.sort_unstable_by(|a, b| b.cmp(a));
                    let count = weights.len();
                    let covered = weights.iter().fold(0_u64, |sum, &n| sum.saturating_add(n));
                    if item.bytes > covered {
                        weights.push(item.bytes - covered);
                    }
                    rectangles(weights, width, height)
                        .into_iter()
                        .take(count)
                        .filter(|r| r.width * width > 2. && r.height * height > 2.)
                        .collect()
                } else {
                    vec![]
                };
                Some(CapacityBlock {
                    rect,
                    parts: model(parts),
                    shade: (i % 5) as i32,
                    row: row as i32,
                    key: field.key.as_str().into(),
                    name: field.label.as_str().into(),
                    size,
                    disabled: field.disabled,
                })
            })
            .collect();

        let available = capacity.available.min(capacity.total);
        let reserved = capacity.reserved.min(capacity.total - available);
        let used = capacity.total - available - reserved;
        let total = capacity.total.max(1) as f64;
        self.view = CapacityView {
            visible: true,
            header,
            note_height,
            map_width,
            gutter,
            available: bytes(available).into(),
            used: bytes(used).into(),
            reserved: bytes(reserved).into(),
            total: bytes(capacity.total).into(),
            used_share: (used as f64 / total) as f32,
            reserved_share: (reserved as f64 / total) as f32,
            blocks: model(blocks),
        };
        self.view.clone()
    }

    pub(crate) fn size(&self, row: usize) -> Option<&SharedString> {
        self.sizes.get(&row)
    }
}

/// Partition contiguous groups as close as possible to half their total
/// weight and split along the longer physical axis. The input is positive.
fn rectangles(
    weights: impl IntoIterator<Item = u64>,
    width: f32,
    height: f32,
) -> Vec<CapacityRect> {
    let mut prefix = vec![0_u128];
    for weight in weights {
        prefix.push(prefix.last().unwrap() + u128::from(weight));
    }
    let mut out = Vec::with_capacity(prefix.len() - 1);
    if prefix.len() > 1 && width > 0. && height > 0. {
        split(
            &prefix,
            CapacityRect {
                x: 0.,
                y: 0.,
                width: 1.,
                height: 1.,
            },
            width / height,
            &mut out,
        );
    }
    out
}

fn split(prefix: &[u128], rect: CapacityRect, aspect: f32, out: &mut Vec<CapacityRect>) {
    if prefix.len() == 2 {
        out.push(rect);
        return;
    }
    let start = prefix[0];
    let sum = prefix[prefix.len() - 1] - start;
    let cuts = &prefix[1..prefix.len() - 1];
    let lower = cuts
        .partition_point(|weight| *weight - start < sum.div_ceil(2))
        .min(cuts.len() - 1);
    let previous = lower.saturating_sub(1);
    let distance = |index: usize| {
        let left = cuts[index] - start;
        left.abs_diff(sum - left)
    };
    let index = if distance(previous) <= distance(lower) {
        previous
    } else {
        lower
    } + 1;
    let fraction = ((prefix[index] - start) as f64 / sum as f64) as f32;
    let mut a = rect.clone();
    let mut b = rect;
    if a.width * aspect > a.height {
        a.width *= fraction;
        b.x += a.width;
        b.width -= a.width;
    } else {
        a.height *= fraction;
        b.y += a.height;
        b.height -= a.height;
    }
    split(&prefix[..=index], a, aspect, out);
    split(&prefix[index..], b, aspect, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;
    use wdeck_protocol::CapacityItem;

    #[test]
    fn unequal_weights_fill_the_viewport_and_survive_wide_sums() {
        let sizes = [u64::MAX, u64::MAX / 3, u64::MAX / 5, 1024];
        let sum: f64 = sizes.iter().map(|size| *size as f64).sum();
        for (width, height) in [(725., 480.), (300., 530.)] {
            let bounds = rectangles(sizes, width, height);
            assert_eq!(bounds.len(), sizes.len());
            for (rect, size) in bounds.iter().zip(sizes) {
                let area = f64::from(rect.width * rect.height);
                assert!((area - size as f64 / sum).abs() < 1e-6);
                assert!(rect.x + rect.width <= 1.000001);
                assert!(rect.y + rect.height <= 1.000001);
            }
        }
    }

    #[test]
    fn odd_weight_splits_closest_to_half() {
        let bounds = rectangles([4, 2, 2, 2, 1], 100., 60.);
        assert_eq!(bounds[2].x, 6. / 11.);
    }

    #[test]
    fn geometry_maps_to_row_keys_and_stays_cached_at_the_same_size() {
        let mut layout = Layout::default();
        let fields = [Field::new("drive", "Drive"), Field::new("games", "Games")];
        let sizes = Capacity {
            total: 100,
            available: 110,
            reserved: 40,
            items: vec![
                CapacityItem {
                    key: "unknown".into(),
                    bytes: 50,
                    children: vec![],
                },
                CapacityItem {
                    key: "games".into(),
                    bytes: 20,
                    children: vec![15, 5],
                },
            ],
        };
        let view = layout.update(&sizes, &fields, 850., 460., false);
        let block = view.blocks.row_data(0).unwrap();
        assert_eq!(view.available, "100 B");
        assert_eq!(view.reserved, "0 B");
        assert_eq!(view.blocks.row_count(), 1);
        assert_eq!(block.row, 1);
        assert_eq!(block.key, "games");
        assert_eq!(layout.size(1), Some(&block.size));
        assert_eq!(block.parts.row_count(), 2);
        let same = layout.update(&sizes, &fields, 850., 460., false);
        assert!(view.blocks == same.blocks);
        let resized = layout.update(&sizes, &fields, 850., 320., false);
        assert!(view.blocks != resized.blocks);
    }
}
