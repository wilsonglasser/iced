//! Compute the damage between frames.
use crate::Viewport;
use crate::core::{Rectangle, Size};

/// Diffs the damage regions given some previous and current primitives.
pub fn diff<T>(
    previous: &[T],
    current: &[T],
    bounds: impl Fn(&T) -> Vec<Rectangle>,
    diff: impl Fn(&T, &T) -> Vec<Rectangle>,
) -> Vec<Rectangle> {
    let damage = previous.iter().zip(current).flat_map(|(a, b)| diff(a, b));

    if previous.len() == current.len() {
        damage.collect()
    } else {
        let (smaller, bigger) = if previous.len() < current.len() {
            (previous, current)
        } else {
            (current, previous)
        };

        // Extend damage by the added/removed primitives
        damage
            .chain(bigger[smaller.len()..].iter().flat_map(bounds))
            .collect()
    }
}

/// Computes the damage regions given some previous and current primitives.
///
/// A primitive added or removed in the middle does not damage the ones that
/// follow it: both lists are matched in order, so whatever is left out of the
/// damage is painted by the same primitives in the same order as before.
pub fn list<T>(
    previous: &[T],
    current: &[T],
    bounds: impl Fn(&T) -> Vec<Rectangle>,
    are_equal: impl Fn(&T, &T) -> bool,
) -> Vec<Rectangle> {
    /// How far apart the two lists may drift and still be matched again.
    const WINDOW: usize = 32;

    // Bounds the comparisons spent on lists with little in common, like the
    // ones of a terminal that scrolled.
    let mut budget = 4 * WINDOW * WINDOW;

    let mut resync = |previous: &[T], current: &[T]| {
        for distance in 1..=WINDOW {
            let mut matches = |a: usize, b: usize| {
                budget = budget.saturating_sub(1);

                match (previous.get(a), current.get(b)) {
                    (Some(a), Some(b)) => budget > 0 && are_equal(a, b),
                    _ => false,
                }
            };

            if matches(distance, distance) {
                return Some((distance, distance));
            }

            for other in 0..distance {
                if matches(other, distance) {
                    return Some((other, distance));
                }

                if matches(distance, other) {
                    return Some((distance, other));
                }
            }

            if budget == 0 {
                break;
            }
        }

        None
    };

    let mut damage = Vec::new();
    let (mut a, mut b) = (0, 0);

    while a < previous.len() && b < current.len() {
        if are_equal(&previous[a], &current[b]) {
            a += 1;
            b += 1;

            continue;
        }

        let (skip_a, skip_b) = resync(&previous[a..], &current[b..]).unwrap_or((1, 1));

        damage.extend(previous[a..a + skip_a].iter().flat_map(&bounds));
        damage.extend(current[b..b + skip_b].iter().flat_map(&bounds));

        a += skip_a;
        b += skip_b;
    }

    damage.extend(previous[a..].iter().flat_map(&bounds));
    damage.extend(current[b..].iter().flat_map(&bounds));
    damage
}

/// Groups the given damage regions that are close together inside the given
/// bounds.
///
/// Every region has a cost of its own, so there are never more than a few: a
/// frame where everything moved is one region again.
pub fn group(damage: Vec<Rectangle>, bounds: Rectangle) -> impl Iterator<Item = Rectangle> {
    /// The area that may be painted for nothing to save a region.
    const AREA_THRESHOLD: f32 = 20_000.0;
    const MAX_REGIONS: usize = 16;

    fn merge(a: &Rectangle, b: &Rectangle) -> Option<Rectangle> {
        let union = a.union(b);

        (union.area() - a.area() - b.area() <= AREA_THRESHOLD).then_some(union)
    }

    let mut regions: Vec<_> = damage
        .into_iter()
        .filter_map(|region| region.intersection(&bounds))
        .filter(|region| region.width >= 1.0 && region.height >= 1.0)
        .collect();

    // In reading order, the pieces of a line of text are next to each other
    regions.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));

    let mut groups: Vec<Rectangle> = Vec::new();

    for region in regions {
        match groups.last_mut() {
            Some(last) if let Some(union) = merge(last, &region) => *last = union,
            _ => groups.push(region),
        }
    }

    // Lines next to each other become a block
    let mut i = 0;

    while i < groups.len() {
        let found = groups[i + 1..]
            .iter()
            .take(MAX_REGIONS)
            .enumerate()
            .find_map(|(offset, other)| Some((i + 1 + offset, merge(&groups[i], other)?)));

        if let Some((other, union)) = found {
            groups[i] = union;
            let _ = groups.remove(other);
        } else {
            i += 1;
        }
    }

    if groups.len() > MAX_REGIONS
        && let Some(all) = groups.iter().copied().reduce(|a, b| a.union(&b))
    {
        groups = vec![all];
    }

    groups.into_iter()
}

/// Converts logical damage into physical screen damage.
pub fn physical(
    damage: impl IntoIterator<Item = Rectangle>,
    viewport: &Viewport,
) -> impl Iterator<Item = Rectangle<u32>> {
    let scale = viewport.scale_factor();

    let viewport = Rectangle::with_size(Size::new(
        viewport.physical_width() as f32,
        viewport.physical_height() as f32,
    ));

    damage
        .into_iter()
        .map(move |region| region * scale)
        .filter_map(move |region| region.expand(2).intersection(&viewport))
        .filter_map(Rectangle::snap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Point;

    /// The damage between two rows of letters, one pixel each, as the letters
    /// that were repainted.
    fn damaged(previous: &str, current: &str) -> String {
        let row = |text: &str| -> Vec<(char, f32)> {
            text.chars().map(|c| (c, c as u32 as f32)).collect()
        };

        list(
            &row(previous),
            &row(current),
            |(_, x)| vec![Rectangle::new(Point::new(*x, 0.0), Size::new(1.0, 1.0))],
            |a, b| a == b,
        )
        .into_iter()
        .filter_map(|region| char::from_u32(region.x as u32))
        .collect()
    }

    #[test]
    fn list_matches_again_after_a_change() {
        assert_eq!(damaged("abcdef", "abcdef"), "");
        assert_eq!(damaged("abcdef", "abXdef"), "cX");
        assert_eq!(damaged("abcdef", "abXcdef"), "X");
        assert_eq!(damaged("abcdef", "adef"), "bc");
        assert_eq!(damaged("abcdef", "aXYZef"), "bcdXYZ");
        assert_eq!(damaged("ab", "abcd"), "cd");
        assert_eq!(damaged("", "ab"), "ab");
    }

    #[test]
    fn list_damages_what_changed_places() {
        // Which one is painted on top depends on the order.
        assert_eq!(damaged("ab", "ba").len(), 2);
    }

    #[test]
    fn group_keeps_far_changes_apart_and_joins_lines() {
        let bounds = Rectangle::with_size(Size::new(1_900.0, 900.0));
        let run = |x: f32, y: f32| Rectangle::new(Point::new(x, y), Size::new(300.0, 30.0));

        // A clock on top and a prompt at the bottom
        let far = vec![run(0.0, 0.0), run(0.0, 800.0)];
        assert_eq!(group(far.clone(), bounds).collect::<Vec<_>>(), far);

        // A screen that scrolled
        let lines = (0..45)
            .flat_map(|row| (0..6).map(move |column| (column, row)))
            .map(|(column, row)| run(column as f32 * 310.0, row as f32 * 19.0))
            .collect();
        assert_eq!(
            group(lines, bounds).collect::<Vec<_>>(),
            vec![Rectangle::with_size(Size::new(1_850.0, 866.0))]
        );

        // Too many to be worth telling apart
        let scattered = (0..22)
            .map(|i| Rectangle::new(Point::new(0.0, i as f32 * 40.0), Size::new(1_900.0, 5.0)))
            .collect();
        assert_eq!(group(scattered, bounds).count(), 1);
    }

    #[test]
    fn list_with_nothing_in_common_is_damaged_whole() {
        let previous: Vec<u32> = (0..2_000).collect();
        let current: Vec<u32> = (10_000..12_000).collect();

        let damage = list(
            &previous,
            &current,
            |_| vec![Rectangle::with_size(Size::UNIT)],
            |a, b| a == b,
        );

        assert_eq!(damage.len(), previous.len() + current.len());
    }
}
