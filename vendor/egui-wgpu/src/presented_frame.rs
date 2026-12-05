use epaint::{ClippedPrimitive, Primitive, TextureId};

#[derive(Default)]
pub(super) struct PresentedFrame {
    size: Option<[u32; 2]>,
    scale: f32,
    background: [f32; 4],
    meshes: Vec<ClippedPrimitive>,
}

pub(super) fn managed_meshes(items: &[ClippedPrimitive]) -> bool {
    items.iter().all(|item| match &item.primitive {
        Primitive::Mesh(mesh) => matches!(mesh.texture_id, TextureId::Managed(_)),
        Primitive::Callback(_) => false,
    })
}

impl PresentedFrame {
    pub(super) fn clear(&mut self) {
        self.size = None;
        self.meshes.clear();
    }

    pub(super) fn matches(
        &self,
        size: [u32; 2],
        scale: f32,
        background: [f32; 4],
        items: &[ClippedPrimitive],
    ) -> bool {
        self.size == Some(size)
            && self.scale == scale
            && self.background == background
            && self.meshes.len() == items.len()
            && self.meshes.iter().zip(items).all(|(previous, current)| {
                if previous.clip_rect != current.clip_rect {
                    return false;
                }
                match (&previous.primitive, &current.primitive) {
                    (Primitive::Mesh(left), Primitive::Mesh(right)) => left == right,
                    _ => false,
                }
            })
    }

    /// Bound all changed triangles in both frames, including removed geometry.
    /// Untouched triangles must have identical vertices, clip, texture and order.
    pub(super) fn damage(
        &self,
        size: [u32; 2],
        scale: f32,
        background: [f32; 4],
        items: &[ClippedPrimitive],
    ) -> Option<epaint::Rect> {
        if self.size != Some(size) || self.scale != scale || self.background != background {
            return None;
        }
        fn triangles(
            items: &[ClippedPrimitive],
        ) -> impl DoubleEndedIterator<Item = (epaint::Rect, TextureId, [epaint::Vertex; 3])> + Clone + '_
        {
            items.iter().flat_map(|item| {
                let Primitive::Mesh(m) = &item.primitive else {
                    unreachable!()
                };
                m.indices.chunks_exact(3).map(move |i| {
                    (
                        item.clip_rect,
                        m.texture_id,
                        [
                            m.vertices[i[0] as usize],
                            m.vertices[i[1] as usize],
                            m.vertices[i[2] as usize],
                        ],
                    )
                })
            })
        }
        let mut old = triangles(&self.meshes);
        let mut new = triangles(items);
        let prefix = old
            .clone()
            .zip(new.clone())
            .take_while(|(a, b)| a == b)
            .count();
        for _ in 0..prefix {
            old.next();
            new.next();
        }
        let suffix = old
            .clone()
            .rev()
            .zip(new.clone().rev())
            .take_while(|(a, b)| a == b)
            .count();
        for _ in 0..suffix {
            old.next_back();
            new.next_back();
        }
        let mut damage = epaint::Rect::NOTHING;
        for (clip, _, vertices) in old.chain(new) {
            let mut bounds = epaint::Rect::NOTHING;
            for v in vertices {
                bounds.extend_with(v.pos);
            }
            let rect = bounds.intersect(clip);
            if rect.is_positive() {
                damage = damage.union(rect);
            }
        }
        // Pad for rasterization and rounding of egui's scissor coordinates.
        damage.is_positive().then(|| damage.expand(2.0 / scale))
    }

    pub(super) fn store(
        &mut self,
        size: [u32; 2],
        scale: f32,
        background: [f32; 4],
        items: &[ClippedPrimitive],
    ) {
        self.size = Some(size);
        self.scale = scale;
        self.background = background;
        self.meshes.clear();
        self.meshes.extend_from_slice(items);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use epaint::{Mesh, emath::Rect};

    #[test]
    fn only_exactly_the_presented_managed_meshes_match() {
        let mut previous = PresentedFrame::default();
        let mut items = [ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(Mesh::default()),
        }];
        let size = [1280, 820];
        let color = [0.0; 4];
        assert!(managed_meshes(&items));
        assert!(!previous.matches(size, 1.0, color, &items));
        previous.store(size, 1.0, color, &items);
        assert!(previous.matches(size, 1.0, color, &items));
        assert!(!previous.matches([820, 1280], 1.0, color, &items));
        assert!(!previous.matches(size, 1.5, color, &items));
        assert!(!previous.matches(size, 1.0, [1.0; 4], &items));
        assert!(!previous.matches(size, 1.0, color, &[]));
        items[0].clip_rect = Rect::NOTHING;
        assert!(!previous.matches(size, 1.0, color, &items));
        items[0].clip_rect = Rect::EVERYTHING;
        let Primitive::Mesh(mesh) = &mut items[0].primitive else {
            unreachable!()
        };
        mesh.indices.push(0);
        assert!(!previous.matches(size, 1.0, color, &items));
        let Primitive::Mesh(mesh) = &mut items[0].primitive else {
            unreachable!()
        };
        mesh.texture_id = TextureId::User(1);
        assert!(!managed_meshes(&items));
        previous.clear();
        assert!(!previous.matches(size, 1.0, color, &[]));
    }
    #[test]
    fn hover_damage_includes_removed_and_inserted_triangles() {
        let size = [1000, 1000];
        let mesh = |x: f32| {
            let mut m = Mesh::default();
            for y in [0.0, 10.0, 900.0] {
                m.add_colored_rect(
                    Rect::from_min_size(
                        epaint::emath::pos2(if y == 10.0 { x } else { 0.0 }, y),
                        epaint::emath::vec2(5.0, 5.0),
                    ),
                    epaint::Color32::WHITE,
                );
            }
            [ClippedPrimitive {
                clip_rect: Rect::EVERYTHING,
                primitive: Primitive::Mesh(m),
            }]
        };
        let mut frame = PresentedFrame::default();
        frame.store(size, 1.0, [0.0; 4], &mesh(20.0));
        let new = mesh(40.0);
        let r = frame.damage(size, 1.0, [0.0; 4], &new).unwrap();
        assert!(
            r.contains(epaint::emath::pos2(20.0, 10.0))
                && r.contains(epaint::emath::pos2(45.0, 15.0))
        );
        assert!(r.max.y < 100.0);
        frame.clear();
        assert!(frame.damage(size, 1.0, [0.0; 4], &new).is_none());
    }

    #[test]
    fn callback_or_external_texture_must_draw_again() {
        let mut item = ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Callback(epaint::PaintCallback {
                rect: Rect::EVERYTHING,
                callback: std::sync::Arc::new(()),
            }),
        };
        assert!(!managed_meshes(std::slice::from_ref(&item)));
        item.primitive = Primitive::Mesh(Mesh::with_texture(TextureId::User(7)));
        assert!(!managed_meshes(&[item]));
    }
}
