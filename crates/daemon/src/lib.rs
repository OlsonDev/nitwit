pub mod capture;
pub mod captured_brightness_publish;
pub mod portal;
pub mod power;
pub mod suspend;
pub mod webcam;

/// What one frame of a source provides for the captured-brightness display.
#[derive(Debug, Clone)]
pub struct Captured {
    /// The first thumbnail, in color if asked.
    pub finest: nitwit_common::Thumb,
    /// The gray mip levels shown as thumbnails, finest first.
    pub levels: Vec<nitwit_common::Thumb>,
    /// The large version shown while the first thumbnail is hovered.
    pub preview: Option<nitwit_common::Thumb>,
}
