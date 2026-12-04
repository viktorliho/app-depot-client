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
