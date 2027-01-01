//! The shape of the session's mouse pointer (the `pointer` request).
//!
//! The server sends the pointer apart from the picture: a resize arrow at a window's edge, the
//! text beam, the hourglass. It is not drawn into the picture here - a client that shows the
//! picture puts the shape under its own mouse, so the pointer moves without the way to the server.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_session::ActiveStageOutput;
use tokio::sync::watch;

/// The last number given to a shape. It counts across connections: a client that waits never
/// mistakes the pointer of a new connection for the one it knows.
static LAST_SEQ: AtomicU64 = AtomicU64::new(0);

/// What the pointer looks like.
#[derive(Debug, Clone)]
pub enum Shape {
    /// The client's own arrow.
    Default,
    Hidden,
    Bitmap(Arc<DecodedPointer>),
}

impl Shape {
    /// The shape an output of the session sets; None when it is about something else.
    pub fn of(output: &ActiveStageOutput) -> Option<Self> {
        match output {
            ActiveStageOutput::PointerDefault => Some(Self::Default),
            ActiveStageOutput::PointerHidden => Some(Self::Hidden),
            // a pointer without a size is how some servers hide it
            ActiveStageOutput::PointerBitmap(p) if p.width == 0 || p.height == 0 => Some(Self::Hidden),
            ActiveStageOutput::PointerBitmap(p) => Some(Self::Bitmap(Arc::clone(p))),
            _ => None,
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Default, Self::Default) | (Self::Hidden, Self::Hidden) => true,
            (Self::Bitmap(a), Self::Bitmap(b)) => {
                Arc::ptr_eq(a, b)
                    || (a.width, a.height, a.hotspot_x, a.hotspot_y) == (b.width, b.height, b.hotspot_x, b.hotspot_y)
                        && a.bitmap_data == b.bitmap_data
            }
            _ => false,
        }
    }
}

/// A shape and its number.
#[derive(Debug, Clone)]
pub struct Pointer {
    pub seq: u64,
    pub shape: Shape,
}

impl Pointer {
    fn new(shape: Shape) -> Self {
        Self { seq: LAST_SEQ.fetch_add(1, Ordering::Relaxed) + 1, shape }
    }
}

/// The pointer of a new connection: the arrow until the server says something else.
pub fn channel() -> (watch::Sender<Pointer>, watch::Receiver<Pointer>) {
    watch::channel(Pointer::new(Shape::Default))
}

/// Takes the shape the server set last; the same one again is no change.
pub fn set(tx: &watch::Sender<Pointer>, shape: Shape) {
    tx.send_if_modified(|now| {
        if now.shape.same(&shape) {
            return false;
        }
        *now = Pointer::new(shape);
        true
    });
}

/// The PNG of a shape.
pub fn png(pointer: &DecodedPointer) -> Result<Vec<u8>, String> {
    let mut image = image::RgbaImage::from_raw(u32::from(pointer.width), u32::from(pointer.height), pointer.bitmap_data.clone())
        .ok_or_else(|| "the pointer's bitmap has another size than it says".to_string())?;
    if inverts_only(&image) {
        image = outlined(&image);
    }
    let mut buffer = std::io::Cursor::new(Vec::new());
    image.write_to(&mut buffer, image::ImageFormat::Png).map_err(|e| e.to_string())?;
    Ok(buffer.into_inner())
}

const BLACK: image::Rgba<u8> = image::Rgba([0, 0, 0, 255]);
const WHITE: image::Rgba<u8> = image::Rgba([255, 255, 255, 255]);

/// Does the pointer do nothing but invert what is under it, like the text beam of Windows? The
/// decoder draws inverted pixels as a chequerboard - a line one pixel wide becomes dots.
fn inverts_only(image: &image::RgbaImage) -> bool {
    let (mut black, mut white) = ([false; 2], [false; 2]);
    for (x, y, pixel) in image.enumerate_pixels().filter(|(_, _, p)| p.0[3] != 0) {
        let field = ((x + y) % 2) as usize;
        match *pixel {
            BLACK => black[field] = true,
            WHITE => white[field] = true,
            _ => return false,
        }
    }
    // one colour on each kind of field, and both there
    (black[0] && white[1] && !white[0] && !black[1]) || (black[1] && white[0] && !white[1] && !black[0])
}

/// The same shape in black with a white edge: to be seen on any ground.
fn outlined(image: &image::RgbaImage) -> image::RgbaImage {
    let (width, height) = image.dimensions();
    let set = |x: u32, y: u32| image.get_pixel(x, y).0[3] != 0;
    image::RgbaImage::from_fn(width, height, |x, y| {
        if set(x, y) {
            return BLACK;
        }
        let near = (x.saturating_sub(1)..=(x + 1).min(width - 1))
            .any(|i| (y.saturating_sub(1)..=(y + 1).min(height - 1)).any(|j| set(i, j)));
        if near { WHITE } else { image::Rgba([0; 4]) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(colour: u8) -> ActiveStageOutput {
        ActiveStageOutput::PointerBitmap(Arc::new(DecodedPointer {
            width: 2,
            height: 1,
            hotspot_x: 1,
            hotspot_y: 0,
            bitmap_data: vec![colour; 8],
        }))
    }

    #[test]
    fn only_another_shape_gets_a_new_number() {
        let (tx, rx) = channel();
        let start = rx.borrow().seq;
        set(&tx, Shape::Default);
        assert_eq!(rx.borrow().seq, start);
        set(&tx, Shape::of(&bitmap(9)).unwrap());
        let first = rx.borrow().seq;
        assert!(first > start);
        set(&tx, Shape::of(&bitmap(9)).unwrap());
        assert_eq!(rx.borrow().seq, first);
        set(&tx, Shape::of(&bitmap(7)).unwrap());
        assert!(rx.borrow().seq > first);
    }

    #[test]
    fn a_pointer_without_a_size_is_hidden() {
        let empty = ActiveStageOutput::PointerBitmap(Arc::new(DecodedPointer::new_invisible()));
        assert!(matches!(Shape::of(&empty), Some(Shape::Hidden)));
    }

    #[test]
    fn the_shape_comes_as_png() {
        let Some(Shape::Bitmap(p)) = Shape::of(&bitmap(200)) else { panic!("a bitmap") };
        let back = image::load_from_memory(&png(&p).unwrap()).unwrap().to_rgba8();
        assert_eq!((back.width(), back.height(), back.get_pixel(1, 0).0), (2, 1, [200; 4]));
    }

    #[test]
    fn a_beam_that_inverts_is_black_with_a_white_edge() {
        // a line down the middle of 3 x 4, as the decoder draws inverted pixels
        let mut beam = image::RgbaImage::new(3, 4);
        for y in 0..4 {
            beam.put_pixel(1, y, if y % 2 == 0 { BLACK } else { WHITE });
        }
        assert!(inverts_only(&beam));
        let drawn = outlined(&beam);
        assert!((0..4).all(|y| *drawn.get_pixel(1, y) == BLACK && *drawn.get_pixel(0, y) == WHITE && *drawn.get_pixel(2, y) == WHITE));
        // an arrow of its own colours stays as it is
        beam.put_pixel(1, 1, BLACK);
        assert!(!inverts_only(&beam));
    }
}
