use super::{size, treemap, AppWindow, Block, Item, Tree};
use crate::scan::SharedTree;
use slint::{Color, Model, ModelExt, ModelRc, VecModel};
use std::collections::HashSet;
fn color(rgb: u32) -> Color {
    Color::from_argb_encoded(0xff000000 | rgb)
}

fn tile_colors(folder: bool, grouped: bool, dark: bool) -> (Color, Color) {
    let (fill, ink) = match (grouped, folder, dark) {
        (true, _, false) => (0xe5e9f0, 0x414e62),
        (true, _, true) => (0x394252, 0xe3e9f3),
        (_, true, false) => (0xc3deff, 0x123e76),
        (_, true, true) => (0x214777, 0xe1eeff),
        (_, false, false) => (0xbdeee1, 0x084f43),
        (_, false, true) => (0x14554e, 0xdbfff4),
    };
    (color(fill), color(ink))
}

pub fn fraction(value: u64, total: u64) -> f32 {
    value as f32 / total.max(1) as f32
}

pub fn percent(share: f32) -> String {
    if share > 0.0 && share < 0.001 {
        "<0.1%".into()
    } else {
        format!("{:.1}%", share * 100.)
    }
}

// Slint requests only the visible rows, so formatted paths don't inflate the scan index.
pub fn rows(tree: SharedTree, root: usize, ids: Vec<usize>, wide: bool) -> ModelRc<Item> {
    let model = VecModel::from(ids);
    ModelRc::new(model.map(move |id| {
        let tree = tree.read().unwrap();
        let node = &tree.nodes[id];
        let share = fraction(node.bytes, tree.nodes[root].bytes);
        Item {
            id: id as i32,
            name: node.name.to_string_lossy().as_ref().into(),
            path: if wide {
                tree.path(id).display().to_string().into()
            } else {
                Default::default()
            },
            folder: node.children.is_some(),
            size: size(node.bytes).into(),
            share,
            percent: percent(share).into(),
            tint: item_tint(node.children.is_some()),
            ..Item::default()
        }
    }))
}

// Freeze the clicked group while the scanner continues reordering siblings.
pub fn snapshot(tree: &Tree, parent: usize, ids: &[usize]) -> ModelRc<Item> {
    let path = tree.path(parent);
    let total = tree.nodes[parent].bytes;
    let entries = ids
        .iter()
        .map(|&id| {
            let n = &tree.nodes[id];
            (id, n.name.clone(), n.bytes, n.children.is_some())
        })
        .collect::<Vec<_>>();
    ModelRc::new(
        VecModel::from(entries).map(move |(id, name, bytes, folder)| {
            let share = fraction(bytes, total);
            Item {
                id: id as i32,
                name: name.to_string_lossy().as_ref().into(),
                path: path.join(name).display().to_string().into(),
                share,
                folder,
                percent: percent(share).into(),
                size: size(bytes).into(),
                tint: item_tint(folder),
                ..Item::default()
            }
        }),
    )
}

fn item_tint(folder: bool) -> Color {
    color(if folder { 0x498add } else { 0x19a58a })
}

fn attribute_letters(attributes: u32) -> String {
    [
        (1, 'R'),
        (2, 'H'),
        (4, 'S'),
        (32, 'A'),
        (512, 'P'),
        (2048, 'C'),
        (16384, 'E'),
    ]
    .into_iter()
    .filter_map(|(flag, letter)| (attributes & flag != 0).then_some(letter))
    .collect()
}

#[derive(Clone, Copy)]
pub struct Sort {
    pub column: i32,
    pub descending: bool,
}

impl Sort {
    // Sort only siblings. Their denominator is shared, so compare bytes for
    // percentages instead of the rounded text in the progress bar.
    fn sort(self, tree: &Tree, ids: &mut [usize]) {
        if matches!(self.column, 1 | 2) && self.descending {
            return;
        }
        ids.sort_unstable_by(|&left, &right| {
            let (a, b) = (&tree.nodes[left], &tree.nodes[right]);
            let order = match self.column {
                0 => a
                    .name
                    .as_encoded_bytes()
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(b.name.as_encoded_bytes().iter().map(u8::to_ascii_lowercase)),
                3 => a
                    .children
                    .as_ref()
                    .map(|_| a.files)
                    .cmp(&b.children.as_ref().map(|_| b.files)),
                4 => a
                    .children
                    .as_ref()
                    .map(|_| a.folders)
                    .cmp(&b.children.as_ref().map(|_| b.folders)),
                5 => a
                    .children
                    .as_ref()
                    .map(|_| a.files + a.folders)
                    .cmp(&b.children.as_ref().map(|_| b.files + b.folders)),
                6 => a.details.modified.cmp(&b.details.modified),
                7 => a.details.attributes.cmp(&b.details.attributes),
                _ => a.bytes.cmp(&b.bytes),
            };
            (if self.descending {
                order.reverse()
            } else {
                order
            })
            .then_with(|| a.name.cmp(&b.name))
        });
    }
}

pub type Outline = Vec<(usize, i32, bool)>;

pub fn outline(tree: &Tree, root: usize, open: &HashSet<usize>, sort: Sort) -> Outline {
    let mut rows = vec![];
    let mut stack = vec![(root, 0)];
    while let Some((id, depth)) = stack.pop() {
        let expanded = open.contains(&id);
        rows.push((id, depth, expanded));
        if expanded {
            let mut children = tree.children(id).to_vec();
            sort.sort(tree, &mut children);
            stack.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
        }
    }
    rows
}

pub fn outline_model(tree: SharedTree, root: usize, rows: Outline) -> ModelRc<Item> {
    ModelRc::new(VecModel::from(rows).map(move |(id, depth, expanded)| {
        let tree = tree.read().unwrap();
        let n = &tree.nodes[id];
        let folder = n.children.is_some();
        let share = fraction(
            n.bytes,
            tree.nodes[if id == root { root } else { n.parent }].bytes,
        );
        let count = |v: u64| {
            if folder {
                v.to_string().into()
            } else {
                slint::SharedString::from("—")
            }
        };
        Item {
            id: id as i32,
            depth,
            expanded,
            expandable: !tree.children(id).is_empty(),
            name: n.name.to_string_lossy().as_ref().into(),
            folder,
            size: size(n.bytes).into(),
            share,
            percent: percent(share).into(),
            count: count(n.files + n.folders),
            modified: n
                .details
                .modified
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default()
                .into(),
            attributes: attribute_letters(n.details.attributes).into(),
            files: count(n.files),
            folders: count(n.folders),
            ..Item::default()
        }
    }))
}

pub fn map(ui: &AppWindow, tree: &Tree, root: usize, branch: &[usize]) {
    let dark = ui.get_dark();
    let tiles = treemap::layout(
        tree,
        root,
        ui.get_canvas_width(),
        ui.get_canvas_height(),
        ui.get_levels() as usize,
        branch,
    );
    let blocks = tiles
        .into_iter()
        .map(|tile| {
            let node = &tree.nodes[tile.id];
            let (fill, ink) = tile_colors(node.children.is_some(), tile.grouped > 0, dark);
            let r = tile.rect;
            Block {
                id: tile.id as i32,
                path: tree.path(tile.id).display().to_string().into(),
                name: if tile.grouped > 0 {
                    format!("小项合计 · {} 项", tile.grouped).into()
                } else {
                    node.name.to_string_lossy().as_ref().into()
                },
                size: size(tile.bytes).into(),
                folder: tile.grouped == 0 && node.children.is_some(),
                grouped: tile.grouped as i32,
                offset: tile.rank as i32,
                expanded: tile.expanded,
                can_expand: tile.can_expand,
                left: r.x as f32,
                top: r.y as f32,
                w: r.w as f32,
                h: r.h as f32,
                fill,
                ink,
            }
        })
        .collect::<Vec<_>>();
    let current = ui.get_blocks();
    if let Some(model) = current.as_any().downcast_ref::<VecModel<Block>>() {
        while model.row_count() > blocks.len() {
            model.remove(model.row_count() - 1);
        }
        let mut remaining = blocks.into_iter();
        for (i, block) in remaining.by_ref().take(model.row_count()).enumerate() {
            if model.row_data(i).as_ref() != Some(&block) {
                model.set_row_data(i, block);
            }
        }
        if remaining.len() > 0 {
            model.extend(remaining);
        }
    } else {
        ui.set_blocks(ModelRc::new(VecModel::from(blocks)));
    }
    ui.set_revision(ui.get_revision().wrapping_add(1));
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    #[test]
    fn tree_rows_report_parent_share_and_hide_collapsed_descendants() {
        let root = std::env::temp_dir().join(format!("outline-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("folder")).unwrap();
        std::fs::write(root.join("folder/file"), [1; 3]).unwrap();
        std::fs::write(root.join("other"), [1]).unwrap();
        let shared = SharedTree::new(
            crate::scan::scan(&root, &Default::default())
                .unwrap()
                .into(),
        );
        let tree = shared.read().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let first = tree.children(0)[0];
        let by_size = Sort {
            column: 2,
            descending: true,
        };
        let folded = outline_model(
            shared.clone(),
            0,
            outline(&tree, 0, &HashSet::from([0]), by_size),
        );
        assert_eq!(folded.row_count(), 3);
        assert_eq!(folded.row_data(1).unwrap().share, 0.75);
        let expanded = HashSet::from([0, first]);
        let reverse = outline(
            &tree,
            0,
            &expanded,
            Sort {
                column: 1,
                descending: false,
            },
        );
        assert_eq!(reverse[1].0, tree.children(0)[1]);
        assert_eq!(reverse[2].0, first);
        assert_eq!(reverse[3].0, tree.children(first)[0]);
        assert_eq!(
            outline(
                &tree,
                0,
                &expanded,
                Sort {
                    column: 0,
                    descending: true
                }
            ),
            reverse
        );
        assert_eq!(tree.children(0)[0], first);
        let rows = outline_model(shared.clone(), 0, outline(&tree, 0, &expanded, by_size));
        assert_eq!(rows.row_count(), 4);
        let file = rows.row_data(2).unwrap();
        assert_eq!((file.depth, file.share), (2, 1.0));
        assert!(!file.modified.is_empty());
        assert_eq!(attribute_letters(0x23), "RHA");
    }
}
