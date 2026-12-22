use crate::scan::Tree;

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    fn inside(self) -> Self {
        Self {
            x: self.x + 4.,
            y: self.y + 30.,
            w: self.w - 8.,
            h: self.h - 34.,
        }
    }

    fn split(self, horizontal: bool, size: f64) -> (Self, Self) {
        if horizontal {
            let w = size;
            (
                Self { w, ..self },
                Self {
                    x: self.x + w,
                    w: self.w - w,
                    ..self
                },
            )
        } else {
            let h = size;
            (
                Self { h, ..self },
                Self {
                    y: self.y + h,
                    h: self.h - h,
                    ..self
                },
            )
        }
    }
}

pub struct Tile {
    pub id: usize,
    pub rect: Rect,
    pub expanded: bool,
    pub can_expand: bool,
    pub rank: usize,
    pub bytes: u64,
    pub grouped: usize,
}

// Reserve enough room for a recognizable icon and a safe hit target after gutters.
const MIN_W: f64 = 48.;
const MIN_H: f64 = 34.;

fn capacity(r: Rect) -> usize {
    (r.w / MIN_W).floor() as usize * (r.h / MIN_H).floor() as usize
}

// Keep the weighted split wherever it fits. Otherwise reserve whole rows or columns
// for each partition so that an extreme size ratio never produces a sliver.
fn partition(sums: &[u64], offset: usize, rect: Rect, emit: &mut impl FnMut(usize, Rect)) {
    if sums.len() < 2 || capacity(rect) < sums.len() - 1 {
        return;
    }
    if sums.len() == 2 {
        emit(offset, rect);
        return;
    }
    let weight = sums[sums.len() - 1] - sums[0];
    let half = sums[0] + weight / 2;
    let right = sums.partition_point(|&s| s < half).clamp(1, sums.len() - 2);
    let cut = if right > 1 && half.abs_diff(sums[right - 1]) < half.abs_diff(sums[right]) {
        right - 1
    } else {
        right
    };
    let horizontal = rect.w >= 2. * MIN_W && (rect.w >= rect.h || rect.h < 2. * MIN_H);
    let (length, unit, lanes) = if horizontal {
        (rect.w, MIN_W, (rect.h / MIN_H) as usize)
    } else {
        (rect.h, MIN_H, (rect.w / MIN_W) as usize)
    };
    let count = sums.len() - 1;
    let slots = (length / unit) as usize;
    let cut = cut.clamp(
        count.saturating_sub((slots - 1) * lanes),
        (slots - 1) * lanes,
    );
    let cut = if cut.div_ceil(lanes) + (count - cut).div_ceil(lanes) > slots {
        cut.div_ceil(lanes) * lanes
    } else {
        cut
    };
    let ideal = (sums[cut] - sums[0]) as f64 / weight as f64 * length;
    let size = ideal.clamp(
        cut.div_ceil(lanes) as f64 * unit,
        length - (count - cut).div_ceil(lanes) as f64 * unit,
    );
    let (a, b) = rect.split(horizontal, size);
    partition(&sums[..=cut], offset, a, emit);
    partition(&sums[cut..], offset + cut, b, emit);
}

pub fn layout(
    tree: &Tree,
    root: usize,
    width: f32,
    height: f32,
    levels: usize,
    branch: &[usize],
) -> Vec<Tile> {
    let mut tiles = Vec::new();
    let rect = Rect {
        x: 0.,
        y: 0.,
        w: width.into(),
        h: height.into(),
    };
    fill(tree, root, rect, 0, (levels, branch), &mut tiles);
    tiles
}

fn fill(
    tree: &Tree,
    root: usize,
    rect: Rect,
    depth: usize,
    expansion: (usize, &[usize]),
    tiles: &mut Vec<Tile>,
) {
    let children = tree.children(root);
    let ids = &children[..children.partition_point(|&id| tree.nodes[id].bytes > 0)];
    let slots = capacity(rect);
    if ids.is_empty() || slots == 0 {
        return;
    }
    // Keep the full denominator. Collapse the sorted tail before it turns into illegible dots.
    let total = tree.nodes[root].bytes;
    let area = rect.w * rect.h;
    // When everything fits, use the actual minimum tile area. Otherwise
    // reserve a slot for the tail and keep the largest item identifiable.
    let limit = if ids.len() <= slots {
        MIN_W * MIN_H
    } else {
        2300.
    };
    let mut separate = ids
        .partition_point(|&id| tree.nodes[id].bytes as f64 * area >= limit * total as f64)
        .clamp(1, 160)
        .min(slots - usize::from(ids.len() > slots));
    if ids.len() - separate == 1 && ids.len() <= slots {
        separate = ids.len();
    }
    let mut weights: Vec<_> = ids[..separate]
        .iter()
        .enumerate()
        .map(|(rank, &id)| (rank, tree.nodes[id].bytes))
        .collect();
    if separate < ids.len() {
        let tail = weights.iter().fold(total, |remaining, (_, bytes)| {
            remaining.saturating_sub(*bytes)
        });
        if tail > 0 {
            let position = weights.partition_point(|&(_, bytes)| bytes >= tail);
            weights.insert(position, (separate, tail));
        }
    }
    let mut sums = vec![0u64];
    for &(_, bytes) in &weights {
        sums.push(sums.last().unwrap().saturating_add(bytes));
    }
    partition(&sums, 0, rect, &mut |index, r| {
        let (rank, bytes) = weights[index];
        let grouped = if rank == separate {
            ids.len() - separate
        } else {
            0
        };
        let id = if grouped > 0 { root } else { ids[rank] };
        let gap = if depth == 0 { 4. } else { 2. };
        let rect = Rect {
            x: r.x + gap / 2.,
            y: r.y + gap / 2.,
            w: r.w - gap,
            h: r.h - gap,
        };
        if rect.w < 2. || rect.h < 2. {
            return;
        }
        let inside = rect.inside();
        // A lone aggregate would just repeat the folder's size. Use the
        // same decision for automatic nesting and single-click navigation.
        let can_expand = grouped == 0 && {
            let required = tree
                .children(id)
                .iter()
                .take(2)
                .filter(|&&child| tree.nodes[child].bytes > 0)
                .count();
            required > 0 && capacity(inside) >= required
        };
        let index = tiles.len();
        tiles.push(Tile {
            id,
            rect,
            expanded: false,
            can_expand,
            rank,
            bytes,
            grouped,
        });
        if can_expand && (depth + 1 < expansion.0 || expansion.1.get(depth) == Some(&id)) {
            // A header inside the base depth reveals one more level in its subtree.
            let nested = if depth + 1 < expansion.0 && expansion.1.last() == Some(&id) {
                (expansion.0 + 1, &[][..])
            } else {
                expansion
            };
            fill(tree, id, inside, depth + 1, nested, tiles);
            tiles[index].expanded = tiles.len() > index + 1;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_folder_keeps_its_identity_until_children_fit() {
        let root = std::env::temp_dir().join(format!("treemap-test-{}", std::process::id()));
        let dir = root.join("JetBrains");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..=6 {
            std::fs::write(dir.join(i.to_string()), vec![0; i]).unwrap();
        }
        let tree = crate::scan::scan(&root, &Default::default()).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let folder = tree.directory(&dir).unwrap();

        // After gutters the folder is 60 x 96, with one slot below its title.
        for levels in [1, 3] {
            let tiles = layout(&tree, 0, 64., 100., levels, &[]);
            assert_eq!(tiles.len(), 1);
            let tile = &tiles[0];
            assert_eq!((tile.id, tile.bytes, tile.grouped), (folder, 21, 0));
            assert!(!tile.expanded && !tile.can_expand);
        }
        // Two available slots, but even the largest child is below the usual threshold.
        let tiles = layout(&tree, 0, 108., 72., 3, &[]);
        assert!(tiles[0].expanded && tiles[0].can_expand);
        assert_eq!(tiles.len(), 3);
        let group = tiles.iter().find(|t| t.grouped > 0).unwrap();
        assert_eq!(
            (group.id, group.rank, group.grouped, group.bytes),
            (folder, 1, 5, 15)
        );
        assert_eq!(tiles[1..].iter().map(|t| t.bytes).sum::<u64>(), 21);

        let zoomed = layout(&tree, folder, 800., 500., 3, &[]);
        assert_eq!(zoomed.len(), 6);
        assert!(zoomed.iter().all(|t| t.grouped == 0));
        assert_eq!(zoomed.iter().map(|t| t.bytes).sum::<u64>(), 21);
    }

    #[test]
    fn combines_small_items_without_losing_bytes() {
        use crate::scan::Node;
        let mut nodes = vec![Node {
            details: Default::default(),
            name: "root".into(),
            parent: 0,
            bytes: 8000,
            files: 4001,
            folders: 0,
            children: Some((1..=4001).collect()),
        }];
        for id in 1..=4001 {
            nodes.push(Node {
                details: Default::default(),
                name: id.to_string().into(),
                parent: 0,
                bytes: if id == 1 { 4000 } else { 1 },
                files: 1,
                folders: 0,
                children: None,
            });
        }
        let tree = Tree {
            root: ".".into(),
            nodes,
            skipped: 0,
        };
        let tiles = layout(&tree, 0, 800., 500., 3, &[]);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[1].grouped, 4000);
        assert_eq!(tiles.iter().map(|t| t.bytes).sum::<u64>(), 8000);
        assert_eq!(tiles[0].rect.w, tiles[1].rect.w);
    }

    #[test]
    fn preserves_proportions_and_bounds_in_both_orientations() {
        let sums = [0, 40, 58, 73, 86, 93, 97, 100];
        for (w, h) in [(700., 300.), (300., 700.), (500., 500.)] {
            let mut seen: Vec<Rect> = vec![];
            partition(&sums, 0, Rect { x: 0., y: 0., w, h }, &mut |i, r| {
                assert_eq!(i, seen.len());
                assert!((r.w * r.h / (w * h) - (sums[i + 1] - sums[i]) as f64 / 100.).abs() < 1e-8);
                assert!(r.x >= 0. && r.y >= 0. && r.x + r.w <= w + 1e-8 && r.y + r.h <= h + 1e-8);
                for s in &seen {
                    assert!(
                        r.x >= s.x + s.w - 1e-8
                            || r.y >= s.y + s.h - 1e-8
                            || s.x >= r.x + r.w - 1e-8
                            || s.y >= r.y + r.h - 1e-8
                    );
                }
                seen.push(r);
            });
            assert_eq!(seen.len(), sums.len() - 1);
        }
    }

    #[test]
    fn no_slivers_even_at_extreme_ratios() {
        for (w, h) in [
            (120., 72.),
            (96., 102.),
            (540., 340.),
            (1040., 80.),
            (64., 501.),
        ] {
            let r = Rect { x: 0., y: 0., w, h };
            for n in 2..=capacity(r) {
                let mut sums = vec![0];
                sums.extend((1..=n).map(|i| 1_000_000 + i as u64));
                let mut count = 0;
                partition(&sums, 0, r, &mut |_, cell| {
                    assert!(cell.w >= MIN_W && cell.h >= MIN_H);
                    count += 1;
                });
                assert_eq!(count, n);
            }
        }
    }

    #[test]
    fn zero_total_has_no_tiles() {
        partition(
            &[0],
            0,
            Rect {
                x: 0.,
                y: 0.,
                w: 800.,
                h: 600.,
            },
            &mut |_, _| panic!("unexpected tile"),
        );
    }
}
