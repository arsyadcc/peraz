//! HEIC/HEIF and AVIF input.
//!
//! FFmpeg decodes the pixels: a photo is usually stored as a grid of tiles, which are stitched
//! with `xstack` and cropped to the image size. FFmpeg does not apply the HEIF transformations
//! or export the color profile with the pixels, so this module reads them from the file's
//! ISO-BMFF boxes (`pitm`, `ipco`, `ipma`, `colr`, `irot`, `imir`) and applies them itself.
//! Transparency is a separate auxiliary image (`iref` type `auxl`, `auxC` alpha type), decoded
//! like the main picture and merged in as its alpha channel.

use std::fmt::Write as _;
use std::path::Path;
use std::process::Stdio;

use image::DynamicImage;
use peraz_core::Alpha;
use serde::Deserialize;

use crate::ffmpeg::{Toolchain, check, command};
use crate::gain_params::{CommonMap, Parameters};
use crate::image::Decoded;
use crate::metadata::Metadata;

/// Decodes a HEIF/AVIF still image with its orientation applied and its ICC profile.
pub fn decode(tools: &Toolchain, input: &Path) -> Result<Decoded, String> {
    let url = file_url(input)?;
    let bytes =
        std::fs::read(input).map_err(|e| format!("cannot read {}: {e}", input.display()))?;
    let properties = read_properties(&bytes);
    let (filter, has_alpha) = picture_filter(tools, &url, &properties)?;
    let mut cmd = command(&tools.ffmpeg);
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-noautorotate",
        "-i",
    ])
    .arg(&url)
    .args([
        "-filter_complex",
        &filter,
        "-map",
        "[out]",
        "-frames:v",
        "1",
    ])
    .args([
        "-c:v",
        "png",
        "-pix_fmt",
        // An HDR picture at 16 bits per channel, with its values as they are stored.
        match (properties.hdr.is_some(), has_alpha) {
            (false, false) => "rgb24",
            (false, true) => "rgba",
            (true, false) => "rgb48be",
            (true, true) => "rgba64be",
        },
        "-f",
        "image2pipe",
        "pipe:1",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let output = cmd
        .output()
        .map_err(|e| format!("could not run {}: {e}", tools.ffmpeg.display()))?;
    if !output.status.success() {
        let failed = check("ffmpeg", output).unwrap_err();
        return Err(format!(
            "cannot decode {}: the picture data is damaged, incomplete, or not supported ({failed})",
            input.display()
        ));
    }
    let mut image = image::load_from_memory_with_format(&output.stdout, image::ImageFormat::Png)
        .map_err(|e| format!("cannot read the decoded picture: {e}"))?;

    for transform in &properties.transforms {
        image = transform.apply(image);
    }
    // The gain map picture, turned like the main one. When it cannot be read, the standard
    // picture is what there is.
    let heif_gain_map = properties.gain_map_description().and_then(|description| {
        let mut pixels = decode_item(tools, &url, description.map_item()).ok()?;
        // The part of the coded gain map that is the gain map.
        if let MapDescription::Auxiliary(AuxiliaryMap {
            shown: Some(shown), ..
        }) = &description
            && let Some((x, y, width, height)) = shown.within((pixels.width(), pixels.height()))
        {
            pixels = pixels.crop_imm(x, y, width, height);
        }
        for transform in &properties.transforms {
            pixels = transform.apply(pixels);
        }
        Some(GainMap {
            pixels,
            picture_size: (image.width(), image.height()),
            description,
        })
    });
    Ok(Decoded {
        image,
        icc: properties.icc,
        metadata: read_metadata(&bytes),
        gain_map: properties.gain_map,
        jpeg_gain_map: None,
        heif_gain_map,
        jxl_gain_map: None,
        hdr: properties.hdr,
        png_color: crate::image::PngColor::default(),
    })
}

/// Decodes one picture item of a HEIF file as it is stored: gray if it is gray, else color.
fn decode_item(
    tools: &Toolchain,
    url: &std::ffi::OsStr,
    item: u32,
) -> Result<DynamicImage, String> {
    let probe = probe_items(tools, url)?;
    let (filter, _) =
        item_filter(&probe, Some(item), "item").ok_or("the file has no such picture")?;
    let gray = probe.streams.iter().any(|stream| {
        item_id(stream.id.as_ref()) == Some(item)
            && stream
                .pix_fmt
                .as_deref()
                .is_some_and(|p| p.starts_with("gray"))
    });
    let (format, range) = if gray {
        ("gray", "scale=in_range=auto:out_range=full,")
    } else {
        ("rgb24", "")
    };
    let mut cmd = command(&tools.ffmpeg);
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-noautorotate",
        "-i",
    ])
    .arg(url)
    .args([
        "-filter_complex",
        &format!("{filter};[item]{range}format={format}[out]"),
    ])
    .args([
        "-map",
        "[out]",
        "-frames:v",
        "1",
        "-c:v",
        "png",
        "-f",
        "image2pipe",
        "pipe:1",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let output = cmd
        .output()
        .map_err(|e| format!("could not run {}: {e}", tools.ffmpeg.display()))?;
    if !output.status.success() {
        return Err(check("ffmpeg", output).unwrap_err().to_string());
    }
    image::load_from_memory_with_format(&output.stdout, image::ImageFormat::Png)
        .map_err(|e| format!("cannot read the decoded picture: {e}"))
}

/// Why a picture that a newer FFmpeg reads cannot be read with this one.
pub(crate) const OLD_FFMPEG: &str = "this FFmpeg is too old for this picture: HEIC, and AVIF with \
     transparency or tiles, need FFmpeg 7 or later (`peraz ffmpeg install` downloads one)";

/// Whether the file says it is a HEIC, AVIF, or other HEIF picture (its main brand).
pub(crate) fn has_heif_brand(path: &Path) -> bool {
    use std::io::Read as _;
    let mut head = [0u8; 12];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok()
        && &head[4..8] == b"ftyp"
        && matches!(
            &head[8..],
            b"heic" | b"heix" | b"heim" | b"heis" | b"mif1" | b"avif"
        )
}

/// What `ffprobe` says about the pictures in a HEIF file.
fn probe_items(tools: &Toolchain, url: &std::ffi::OsStr) -> Result<Probe, String> {
    let run = |with_groups: bool| {
        let mut cmd = command(&tools.ffprobe);
        cmd.args(["-v", "error", "-print_format", "json", "-show_streams"]);
        if with_groups {
            cmd.arg("-show_stream_groups");
        }
        let output = cmd
            .arg("-i")
            .arg(url)
            .output()
            .map_err(|e| format!("could not run {}: {e}", tools.ffprobe.display()))?;
        check("ffprobe", output).map_err(|e| e.to_string())
    };
    // Before FFmpeg 7, ffprobe has no stream groups and rejects the option.
    let (json, only_primary) = match run(true) {
        Err(message) if message.contains("show_stream_groups") => (run(false)?, true),
        other => (other?, false),
    };
    let mut probe: Probe =
        serde_json::from_str(&json).map_err(|e| format!("unexpected ffprobe output: {e}"))?;
    probe.only_primary = only_primary;
    Ok(probe)
}

fn file_url(path: &Path) -> Result<std::ffi::OsString, String> {
    let absolute = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut url = std::ffi::OsString::from("file:");
    url.push(absolute.as_os_str());
    Ok(url)
}

#[derive(Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    #[serde(default)]
    stream_groups: Vec<ProbeGroup>,
    /// FFmpeg before version 7: it shows at most the main picture, and leaves out the others
    /// (transparency, a gain map) without a word.
    #[serde(skip)]
    only_primary: bool,
}

#[derive(Deserialize)]
struct ProbeStream {
    index: u32,
    /// The HEIF item ID, in hex (`0x7`).
    id: Option<String>,
    codec_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
    #[serde(default)]
    disposition: ProbeDisposition,
}

#[derive(Deserialize, Default)]
struct ProbeDisposition {
    #[serde(default)]
    dependent: u8,
}

#[derive(Deserialize)]
struct ProbeGroup {
    /// The HEIF item ID of the grid, in hex.
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    components: Vec<TileGrid>,
    /// The group's streams: tiles refer to them by position in this list.
    #[serde(default)]
    streams: Vec<GroupStream>,
}

#[derive(Deserialize)]
struct GroupStream {
    index: u32,
}

impl ProbeGroup {
    /// The tile grid, with tiles pointing at the file's stream indexes.
    fn grid(&self) -> Option<TileGrid> {
        if self.kind.as_deref() != Some("Tile Grid") {
            return None;
        }
        let grid = self.components.first()?;
        let subcomponents = grid
            .subcomponents
            .iter()
            .map(|tile| {
                let stream = self.streams.get(usize::try_from(tile.stream_index).ok()?)?;
                Some(Tile {
                    stream_index: stream.index,
                    ..*tile
                })
            })
            .collect::<Option<Vec<_>>>()?;
        (!subcomponents.is_empty()).then_some(TileGrid {
            subcomponents,
            ..*grid
        })
    }
}

#[derive(Deserialize)]
struct TileGrid {
    width: u32,
    height: u32,
    #[serde(default)]
    horizontal_offset: u32,
    #[serde(default)]
    vertical_offset: u32,
    #[serde(default)]
    subcomponents: Vec<Tile>,
}

#[derive(Deserialize, Clone, Copy)]
struct Tile {
    stream_index: u32,
    #[serde(rename = "tile_horizontal_offset")]
    x: u32,
    #[serde(rename = "tile_vertical_offset")]
    y: u32,
}

/// Parses the `0x7`-style item IDs that `ffprobe` prints.
fn item_id(id: Option<&String>) -> Option<u32> {
    u32::from_str_radix(id?.strip_prefix("0x")?, 16).ok()
}

/// Builds the filter graph that produces the full picture as `[out]`: the primary item, with
/// its alpha item merged in when there is one. Returns whether the picture has alpha.
fn picture_filter(
    tools: &Toolchain,
    url: &std::ffi::OsStr,
    properties: &Properties,
) -> Result<(String, bool), String> {
    let probe = probe_items(tools, url)?;
    let (color, size) = match item_filter(&probe, properties.primary, "color") {
        Some(found) => found,
        // A guess could be a single tile.
        None if probe.only_primary => return Err(OLD_FFMPEG.to_owned()),
        None => fallback_filter(&probe, "color").ok_or("the file contains no picture")?,
    };
    let alpha = properties
        .alpha
        .and_then(|item| item_filter(&probe, Some(item), "alpha"));
    if alpha.is_none() && properties.alpha.is_some() && probe.only_primary {
        // Never drop the transparency silently.
        return Err(OLD_FFMPEG.to_owned());
    }
    if let Some((alpha, _)) = alpha {
        // The alpha plane may be stored at another size, and with limited-range values.
        return Ok((
            format!(
                "{color};{alpha};[alpha]scale=w={}:h={}:in_range=auto:out_range=full,format=gray[a];\
                 [color]format=rgb24[c];[c][a]alphamerge,format=rgba[out]",
                size.0, size.1
            ),
            true,
        ));
    }
    // Pictures that carry alpha themselves (a GIF's transparent color, AVIF with yuva).
    let own_alpha = probe.streams.iter().any(|s| {
        s.pix_fmt
            .as_deref()
            .is_some_and(|p| Alpha::from_pixel_format(p) != Alpha::Absent && !p.starts_with("gray"))
    });
    Ok((format!("{color};[color]null[out]"), own_alpha))
}

/// The filter that produces `item` (a tile grid or a single picture) as `[label]`, and its size.
fn item_filter(probe: &Probe, item: Option<u32>, label: &str) -> Option<(String, (u32, u32))> {
    let item = item?;
    if let Some(grid) = probe
        .stream_groups
        .iter()
        .find(|g| item_id(g.id.as_ref()) == Some(item))
        .and_then(ProbeGroup::grid)
    {
        return Some((grid_filter(&grid, label), (grid.width, grid.height)));
    }
    let stream = probe.streams.iter().find(|s| {
        s.codec_type.as_deref() == Some("video") && item_id(s.id.as_ref()) == Some(item)
    })?;
    Some((
        format!("[0:{}]null[{label}]", stream.index),
        (stream.width?, stream.height?),
    ))
}

/// When the primary item is unknown: the first tile grid, else the first independent picture.
fn fallback_filter(probe: &Probe, label: &str) -> Option<(String, (u32, u32))> {
    if let Some(grid) = probe.stream_groups.iter().find_map(ProbeGroup::grid) {
        return Some((grid_filter(&grid, label), (grid.width, grid.height)));
    }
    let videos = || {
        probe
            .streams
            .iter()
            .filter(|s| s.codec_type.as_deref() == Some("video"))
    };
    let stream = videos()
        .find(|s| s.disposition.dependent == 0)
        .or_else(|| videos().next())?;
    Some((
        format!("[0:{}]null[{label}]", stream.index),
        (stream.width.unwrap_or(0), stream.height.unwrap_or(0)),
    ))
}

fn grid_filter(grid: &TileGrid, label: &str) -> String {
    let inputs = grid.subcomponents.iter().fold(String::new(), |mut acc, t| {
        let _ = write!(acc, "[0:{}]", t.stream_index);
        acc
    });
    let layout: Vec<String> = grid
        .subcomponents
        .iter()
        .map(|t| format!("{}_{}", t.x, t.y))
        .collect();
    // `exact`: an odd size is cropped as asked, not rounded down to the color subsampling.
    let crop = format!(
        "crop={}:{}:{}:{}:exact=1",
        grid.width, grid.height, grid.horizontal_offset, grid.vertical_offset
    );
    if grid.subcomponents.len() == 1 {
        return format!("{inputs}{crop}[{label}]");
    }
    format!(
        "{inputs}xstack=inputs={}:layout={}:fill=black,{crop}[{label}]",
        grid.subcomponents.len(),
        layout.join("|")
    )
}

/// A HEIF transformative property, applied to the decoded picture in file order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transform {
    /// `irot`: rotate counterclockwise by this many quarter turns.
    Rotate { quarter_turns: u8 },
    /// `imir` axis 0: mirror about the horizontal axis (top and bottom swap).
    FlipVertical,
    /// `imir` axis 1: mirror about the vertical axis (left and right swap).
    FlipHorizontal,
}

impl Transform {
    fn apply(self, image: DynamicImage) -> DynamicImage {
        match self {
            // `image` rotates clockwise, HEIF counterclockwise.
            Self::Rotate { quarter_turns: 1 } => image.rotate270(),
            Self::Rotate { quarter_turns: 2 } => image.rotate180(),
            Self::Rotate { quarter_turns: 3 } => image.rotate90(),
            Self::Rotate { .. } => image,
            Self::FlipVertical => image.flipv(),
            Self::FlipHorizontal => image.fliph(),
        }
    }
}

/// What Peraz needs from a HEIF file's item properties.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Properties {
    /// The primary item's ID.
    pub primary: Option<u32>,
    /// The item holding the primary item's transparency, if any.
    pub alpha: Option<u32>,
    pub icc: Option<Vec<u8>>,
    pub transforms: Vec<Transform>,
    /// The file holds an HDR gain map for its picture.
    pub gain_map: bool,
    /// The gain map as ISO 21496-1 stores it, when the file has one that way.
    pub tone_map: Option<ToneMap>,
    /// The gain map as iPhones stored it before that standard, when the file has one that way.
    pub auxiliary_map: Option<AuxiliaryMap>,
    /// The picture is HDR by its transfer function (PQ or HLG), as its color description
    /// (`colr` of type `nclx`) says, with its light levels (`clli`) when it has them.
    pub hdr: Option<crate::hdr::HdrColor>,
}

impl Properties {
    /// What the file says about its gain map: the standard's way first.
    fn gain_map_description(&self) -> Option<MapDescription> {
        let iso = self.tone_map.clone().map(MapDescription::Iso);
        iso.or_else(|| self.auxiliary_map.clone().map(MapDescription::Auxiliary))
    }
}

/// A gain map stored the ISO 21496-1 way: an item of type `tmap` derived from the primary
/// picture and a gain map picture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToneMap {
    /// The item that holds the gain map picture.
    pub map_item: u32,
    /// The `tmap` item's data: how the gain map is applied.
    pub metadata: Vec<u8>,
    /// The properties of the `tmap` item that describe the HDR rendition (its color coding,
    /// bit depth, and light levels), as whole boxes.
    pub rendition: Vec<Vec<u8>>,
}

/// A gain map stored as iPhones did before ISO 21496-1: an auxiliary picture of the primary
/// one, of the type `urn:com:apple:photo:2020:aux:hdrgainmap`, described by an XMP packet of
/// its own. How much brighter the HDR rendition goes is in that packet, or in the maker note
/// of the picture's EXIF.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuxiliaryMap {
    /// The item that holds the gain map picture.
    pub map_item: u32,
    /// The XMP packet that describes the gain map picture.
    pub xmp: Option<Vec<u8>>,
    /// The part of the coded gain map picture that is the gain map (`clap`).
    pub shown: Option<CleanAperture>,
    /// An EXIF block with nothing but the maker note values that give the HDR headroom
    /// ([`crate::exif::apple_hdr_note`]), when the picture's EXIF has them.
    pub headroom_note: Option<Vec<u8>>,
}

/// `clap`: the part of a coded picture that is shown. Its size, and how far its center is
/// from the coded picture's center, as fractions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanAperture {
    width: u32,
    height: u32,
    right: (i32, u32),
    down: (i32, u32),
}

impl CleanAperture {
    fn of(payload: &[u8]) -> Option<Self> {
        let number = |at: usize| be32(payload, at);
        // Eight numbers: width, height, and the two offsets, each a numerator and a
        // denominator. Only whole sizes are understood.
        let whole = |at: usize| {
            let (count, parts) = (number(at)?, number(at + 4)?);
            (parts != 0 && count % parts == 0).then(|| count / parts)
        };
        let offset = |at: usize| {
            let (count, parts) = (number(at)?.cast_signed(), number(at + 4)?);
            (parts != 0).then_some((count, parts))
        };
        Some(CleanAperture {
            width: whole(0)?,
            height: whole(8)?,
            right: offset(16)?,
            down: offset(24)?,
        })
    }

    /// The shown part of a picture coded at `size`: its left, top, width, and height. `None`
    /// when that is not a whole number of pixels inside the picture.
    fn within(&self, size: (u32, u32)) -> Option<(u32, u32, u32, u32)> {
        // The shown part's center is the coded picture's center, moved by the offset.
        let start = |coded: u32, shown: u32, (count, parts): (i32, u32)| {
            let (parts, spare) = (i64::from(parts), i64::from(coded) - i64::from(shown));
            let doubled = 2 * i64::from(count) + spare * parts;
            let start = u32::try_from(doubled.div_euclid(2 * parts)).ok()?;
            (start.checked_add(shown)? <= coded).then_some(start)
        };
        Some((
            start(size.0, self.width, self.right)?,
            start(size.1, self.height, self.down)?,
            self.width,
            self.height,
        ))
    }
}

/// What a HEIF file says about its gain map, besides the picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapDescription {
    Iso(ToneMap),
    Auxiliary(AuxiliaryMap),
}

impl MapDescription {
    fn map_item(&self) -> u32 {
        match self {
            MapDescription::Iso(tone_map) => tone_map.map_item,
            MapDescription::Auxiliary(map) => map.map_item,
        }
    }
}

/// A gain map taken from a HEIF file: its picture, upright like the main one, and what the
/// file says about it.
#[derive(Debug, Clone)]
pub struct GainMap {
    pub pixels: DynamicImage,
    /// The main picture's size, upright.
    pub picture_size: (u32, u32),
    pub description: MapDescription,
}

impl GainMap {
    /// The gain map in the common form, for another format. `None` when the file does not
    /// say how it is applied in a way that is understood.
    #[must_use]
    pub fn common(&self) -> Option<CommonMap> {
        match &self.description {
            // The item's data: a version (0), then the standard's binary form.
            MapDescription::Iso(tone_map) => {
                let (version, parameters) = tone_map.metadata.split_first()?;
                let pixels = if self.pixels.color().channel_count() == 1 {
                    DynamicImage::ImageLuma8(self.pixels.to_luma8())
                } else {
                    DynamicImage::ImageRgb8(self.pixels.to_rgb8())
                };
                Some(CommonMap {
                    pixels,
                    picture_size: self.picture_size,
                    parameters: Parameters::of_iso(parameters).filter(|_| *version == 0)?,
                })
            }
            // An older iPhone photo: only a headroom, from the maker note.
            MapDescription::Auxiliary(map) => {
                let headroom = crate::exif::apple_headroom(map.headroom_note.as_deref()?)?;
                Some(CommonMap::of_apple(
                    &self.pixels,
                    self.picture_size,
                    headroom,
                ))
            }
        }
    }

    /// A gain map from another format, stored the standard's way. The HDR rendition is
    /// described as PQ with 10 bits per channel, which is what such files usually say; the
    /// gain is applied in the picture's own color space either way.
    #[must_use]
    pub fn of_common(map: &CommonMap) -> Self {
        let rendition = vec![
            [
                &19u32.to_be_bytes()[..],
                b"colrnclx",
                &[0, 1, 0, 16, 0, 6, 0x80],
            ]
            .concat(),
            [
                &16u32.to_be_bytes()[..],
                b"pixi",
                &[0, 0, 0, 0, 3, 10, 10, 10],
            ]
            .concat(),
        ];
        Self {
            pixels: map.pixels.clone(),
            picture_size: map.picture_size,
            description: MapDescription::Iso(ToneMap {
                map_item: 0,
                metadata: [&[0][..], &map.parameters.iso()].concat(),
                rendition,
            }),
        }
    }

    /// The gain map's pixels for a picture that is now `size` (upright): scaled by the same
    /// factor as the picture, so it keeps its proportion to it; to even sides when `even`.
    #[must_use]
    pub fn pixels_for(&self, size: (u32, u32), even: bool) -> DynamicImage {
        let scaled = |length: u32, now: u32, was: u32| {
            let pixels = u64::from(length) * u64::from(now) / u64::from(was.max(1));
            let pixels = u32::try_from(pixels).unwrap_or(u32::MAX);
            if even {
                let pixels = pixels.max(2);
                pixels + pixels % 2
            } else {
                pixels.max(1)
            }
        };
        let wanted = (
            scaled(self.pixels.width(), size.0, self.picture_size.0),
            scaled(self.pixels.height(), size.1, self.picture_size.1),
        );
        if wanted == (self.pixels.width(), self.pixels.height()) {
            self.pixels.clone()
        } else {
            self.pixels
                .resize_exact(wanted.0, wanted.1, image::imageops::FilterType::Lanczos3)
        }
    }
}

/// The `auxC` type of an HDR gain map as Apple's cameras store it.
pub(crate) const APPLE_GAIN_MAP: &[u8] = b"urn:com:apple:photo:2020:aux:hdrgainmap";

/// `auxC` types that mark an auxiliary image as an alpha plane (HEVC and AV1 conventions).
const ALPHA_TYPES: &[&[u8]] = &[
    b"urn:mpeg:hevc:2015:auxid:1",
    b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
];

/// Reads the primary item, its alpha item, ICC profile, and transformations. Malformed or missing boxes yield
/// empty properties: the picture still decodes, just without them.
pub fn read_properties(file: &[u8]) -> Properties {
    let mut properties = parse_properties(file).unwrap_or_default();
    if let Some(map) = &mut properties.auxiliary_map {
        let exif = read_metadata(file).exif;
        map.headroom_note = exif.as_deref().and_then(crate::exif::apple_hdr_note);
    }
    properties
}

fn parse_properties(file: &[u8]) -> Option<Properties> {
    let layout = Layout::of(file)?;
    let primary = layout.primary;
    let own = layout.properties_of(primary);
    // Alpha planes, not depth maps or gain maps.
    let alpha = layout.auxiliary_of(ALPHA_TYPES);
    let auxiliary_map = layout
        .auxiliary_of(&[APPLE_GAIN_MAP])
        .map(|map_item| AuxiliaryMap {
            map_item,
            // The XMP item that describes the gain map picture, not the main one.
            xmp: layout
                .described
                .iter()
                .filter(|(_, to)| *to == map_item)
                .filter_map(|(from, _)| layout.data_of(*from))
                .find(|data| data.windows(10).any(|w| w == b"HDRGainMap")),
            shown: layout
                .properties_of(map_item)
                .iter()
                .find(|b| &b.kind == b"clap")
                .and_then(|b| CleanAperture::of(b.payload)),
            headroom_note: None,
        });
    let gain_map = layout.tone_map_item.is_some() || auxiliary_map.is_some();
    let tone_map = layout.tone_map_item.and_then(|item| {
        // The `tmap` item is derived from the primary picture, then the gain map picture.
        let sources: Vec<u32> = layout
            .derived
            .iter()
            .filter(|(from, _)| *from == item)
            .map(|(_, to)| *to)
            .collect();
        let [base, map_item] = sources[..] else {
            return None;
        };
        let metadata = layout.data_of(item)?;
        (base == primary).then(|| tone_map(map_item, metadata, &layout.properties_of(item)))
    });

    let icc_of = |b: &Bx| {
        (&b.kind == b"colr")
            .then(|| icc_payload(b.payload))
            .flatten()
    };
    // Grid images sometimes attach the profile only to their tiles: fall back to any profile.
    let icc = own
        .iter()
        .find_map(icc_of)
        .or_else(|| layout.properties.iter().find_map(icc_of));
    let transforms = transforms_of(&own);
    // The color description may be on a grid's tiles only: the items the primary one is
    // derived from. (Another item's is not the picture's: a gain map's HDR rendition has one.)
    let described = |b: &Bx| hdr_color(b.payload).filter(|_| &b.kind == b"colr");
    let tiles = layout.derived.iter().filter(|(from, _)| *from == primary);
    let hdr = own
        .iter()
        .find_map(described)
        .or_else(|| {
            tiles
                .flat_map(|(_, tile)| layout.properties_of(*tile))
                .find_map(|b| described(&b))
        })
        .map(|mut color| {
            // `clli`: the brightest pixel and the brightest frame average, 16 bits each.
            let levels = own.iter().find(|b| &b.kind == b"clli").map(|b| b.payload);
            color.light_level = levels.and_then(|l| Some((be16(l, 0)?, be16(l, 2)?)));
            color
        });
    Some(Properties {
        primary: Some(primary),
        alpha,
        icc,
        transforms,
        gain_map,
        tone_map,
        auxiliary_map,
        hdr,
    })
}

/// `colr` of type `nclx`: the primaries and the transfer function (16 bits each, then the
/// matrix and the range), when the transfer function is an HDR one.
fn hdr_color(colr: &[u8]) -> Option<crate::hdr::HdrColor> {
    if colr.get(..4)? != b"nclx" {
        return None;
    }
    let code = |at: usize| u8::try_from(be16(colr, at)?).ok();
    crate::hdr::HdrColor::of_codes(code(4)?, code(6)?)
}

/// The parts of a HEIF file's `meta` box that say what its items are and how they belong
/// together.
struct Layout<'a> {
    file: &'a [u8],
    primary: u32,
    /// The property list (`ipco`).
    properties: Vec<Bx<'a>>,
    /// For each item, the places of its properties in the list, from 1 (`ipma`).
    associations: Vec<(u32, Vec<u16>)>,
    /// `auxl` references: an auxiliary picture and its main one.
    auxiliary: Vec<(u32, u32)>,
    /// `dimg` references: a derived item and one of its sources, in file order.
    derived: Vec<(u32, u32)>,
    /// `cdsc` references: an item of metadata and the item it describes.
    described: Vec<(u32, u32)>,
    /// ISO 21496-1 stores a gain map with an item of type `tmap`, which says how it is applied
    /// and is derived from the picture and the gain map picture.
    tone_map_item: Option<u32>,
    locations: Option<&'a [u8]>,
    inline_data: Option<&'a [u8]>,
}

impl<'a> Layout<'a> {
    fn of(file: &'a [u8]) -> Option<Self> {
        let meta = boxes(file).find(|b| &b.kind == b"meta")?;
        let meta_children = meta.payload.get(4..)?; // full box: version + flags
        let mut layout = Layout {
            file,
            primary: 0,
            properties: Vec::new(),
            associations: Vec::new(),
            auxiliary: Vec::new(),
            derived: Vec::new(),
            described: Vec::new(),
            tone_map_item: None,
            locations: None,
            inline_data: None,
        };
        let mut primary = None;
        for child in boxes(meta_children) {
            match &child.kind {
                b"iref" => {
                    layout.auxiliary = references(child.payload, *b"auxl")?;
                    layout.derived = references(child.payload, *b"dimg")?;
                    layout.described = references(child.payload, *b"cdsc")?;
                }
                b"iinf" => layout.tone_map_item = item_of_type(child.payload, *b"tmap"),
                b"iloc" => layout.locations = Some(child.payload),
                b"idat" => layout.inline_data = Some(child.payload),
                b"pitm" => primary = Some(primary_item(child.payload)?),
                b"iprp" => {
                    for part in boxes(child.payload) {
                        match &part.kind {
                            b"ipco" => layout.properties = boxes(part.payload).collect(),
                            b"ipma" => layout.associations.extend(parse_ipma(part.payload)?),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        layout.primary = primary?;
        Some(layout)
    }

    /// The properties of one item, in the order the file associates them.
    fn properties_of(&self, id: u32) -> Vec<Bx<'a>> {
        self.associations
            .iter()
            .filter(|(item, _)| *item == id)
            .flat_map(|(_, indexes)| indexes.iter())
            .filter_map(|&i| self.properties.get(usize::from(i).checked_sub(1)?).copied())
            .collect()
    }

    /// The auxiliary picture of the primary item whose `auxC` type is one of `types`.
    fn auxiliary_of(&self, types: &[&[u8]]) -> Option<u32> {
        self.auxiliary
            .iter()
            .filter(|(_, to)| *to == self.primary)
            .map(|(from, _)| *from)
            .find(|&item| {
                self.properties_of(item).iter().any(|b| {
                    &b.kind == b"auxC"
                        && b.payload.get(4..).is_some_and(|urn| {
                            let urn = urn.split(|c| *c == 0).next().unwrap_or_default();
                            types.contains(&urn)
                        })
                })
            })
    }

    /// The data of one item.
    fn data_of(&self, item: u32) -> Option<Vec<u8>> {
        item_data(self.file, self.locations?, self.inline_data, item)
    }
}

/// One coded picture of a HEIF file: its data, and its properties as whole boxes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodedItem {
    pub data: Vec<u8>,
    pub properties: Vec<Vec<u8>>,
}

/// The primary picture of a HEIF file and its alpha picture, as they are coded: for a file
/// whose pictures are each one item (not a grid of tiles).
pub(crate) fn coded_pictures(file: &[u8]) -> Option<(CodedItem, Option<CodedItem>)> {
    let layout = Layout::of(file)?;
    let coded = |item: u32| -> Option<CodedItem> {
        Some(CodedItem {
            data: layout.data_of(item)?,
            properties: layout
                .properties_of(item)
                .iter()
                .filter_map(|b| make_box(b.kind, b.payload))
                .collect(),
        })
    };
    let alpha = match layout.auxiliary_of(ALPHA_TYPES) {
        Some(item) => Some(coded(item)?),
        None => None,
    };
    Some((coded(layout.primary)?, alpha))
}

/// `pitm`: the primary item's ID (16 bits in version 0, 32 bits after).
fn primary_item(payload: &[u8]) -> Option<u32> {
    match *payload.first()? {
        0 => be16(payload, 4).map(u32::from),
        _ => be32(payload, 4),
    }
}

/// The turns and flips among an item's properties, in file order.
fn transforms_of(properties: &[Bx]) -> Vec<Transform> {
    properties
        .iter()
        .filter_map(|b| match &b.kind {
            b"irot" => Some(Transform::Rotate {
                quarter_turns: b.payload.first()? & 3,
            }),
            b"imir" => Some(if b.payload.first()? & 1 == 0 {
                Transform::FlipVertical
            } else {
                Transform::FlipHorizontal
            }),
            _ => None,
        })
        .collect()
}

/// What a file says about its gain map: the data of its `tmap` item, and the properties of
/// that item that describe the HDR rendition.
fn tone_map(map_item: u32, metadata: Vec<u8>, rendition: &[Bx]) -> ToneMap {
    ToneMap {
        map_item,
        metadata,
        rendition: rendition
            .iter()
            .filter(|b| matches!(&b.kind, b"colr" | b"pixi" | b"clli" | b"mdcv" | b"amve"))
            .filter_map(|b| make_box(b.kind, b.payload))
            .collect(),
    }
}

/// `iinf`: the first of its items (`infe`, version 2 or 3) that has this type.
fn item_of_type(payload: &[u8], kind: [u8; 4]) -> Option<u32> {
    let version = *payload.first()?;
    // After the version and flags: the number of items, in 2 or 4 bytes.
    let entries = payload.get(if version == 0 { 6 } else { 8 }..)?;
    boxes(entries)
        .filter(|entry| &entry.kind == b"infe")
        .find_map(|entry| match entry.payload.first() {
            // Version and flags, the item's ID (2 bytes, or 4 in version 3), a protection
            // index (2 bytes), then the type.
            Some(2) if entry.payload.get(8..12) == Some(&kind) => {
                be16(entry.payload, 4).map(u32::from)
            }
            Some(3) if entry.payload.get(10..14) == Some(&kind) => be32(entry.payload, 4),
            _ => None,
        })
}

/// Reads the EXIF and XMP items of a HEIF file. What cannot be followed is left out.
pub fn read_metadata(file: &[u8]) -> Metadata {
    let mut metadata = Metadata::default();
    let Some(meta) = boxes(file).find(|b| &b.kind == b"meta") else {
        return metadata;
    };
    let children = meta.payload.get(4..).unwrap_or_default();
    let child = |kind: &[u8; 4]| boxes(children).find(|b| &b.kind == kind);
    let (Some(infos), Some(locations)) = (child(b"iinf"), child(b"iloc")) else {
        return metadata;
    };
    let inline_data = child(b"idat").map(|b| b.payload);
    // Metadata that describes another item than the primary picture (a gain map's XMP) is
    // not the picture's.
    let primary = child(b"pitm").and_then(|b| primary_item(b.payload));
    let described = child(b"iref")
        .and_then(|b| references(b.payload, *b"cdsc"))
        .unwrap_or_default();
    let of_another = |id: u32| {
        let mut targets = described.iter().filter(|(from, _)| *from == id);
        let mut targets = targets.by_ref().map(|(_, to)| Some(*to)).peekable();
        targets.peek().is_some() && primary.is_some() && targets.all(|to| to != primary)
    };
    // The item list: a version, then a count (16 or 32 bits), then one `infe` box per item.
    let entries = match infos.payload.first() {
        Some(0) => infos.payload.get(6..),
        Some(_) => infos.payload.get(8..),
        None => None,
    };
    for info in boxes(entries.unwrap_or_default()).filter(|b| &b.kind == b"infe") {
        // Versions 2 and 3: an item ID (16 or 32 bits), a protection index, a type, a name,
        // and for `mime` items the content type.
        let (id, rest) = match info.payload.first() {
            Some(2) => (be16(info.payload, 4).map(u32::from), info.payload.get(6..)),
            Some(3) => (be32(info.payload, 4), info.payload.get(8..)),
            _ => (None, None),
        };
        let (Some(id), Some(rest)) = (id, rest) else {
            continue;
        };
        let Some(kind) = rest.get(2..6) else { continue };
        let mut texts = rest.get(6..).unwrap_or_default().split(|b| *b == 0);
        let content_type = texts.nth(1).unwrap_or_default();
        let is_xmp = kind == b"mime" && content_type == b"application/rdf+xml";
        if (kind != b"Exif" && !is_xmp) || of_another(id) {
            continue;
        }
        let Some(data) = item_data(file, locations.payload, inline_data, id) else {
            continue;
        };
        if is_xmp {
            if metadata.xmp.is_none() {
                metadata.set_xmp(data);
            }
        } else if metadata.exif.is_none() {
            // The item starts with the offset of the TIFF structure after these four bytes.
            let skip = be32(&data, 0).and_then(|n| usize::try_from(n).ok());
            if let Some(block) = skip.and_then(|skip| data.get(4usize.checked_add(skip)?..)) {
                metadata.set_exif(block);
            }
        }
    }
    metadata
}

/// The data of one item, gathered from the places the `iloc` box lists for it: in the file, or
/// in the `idat` box.
fn item_data(file: &[u8], iloc: &[u8], idat: Option<&[u8]>, wanted: u32) -> Option<Vec<u8>> {
    let version = *iloc.first()?;
    let sizes = iloc.get(4..6)?;
    let (offset_size, length_size) = (usize::from(sizes[0] >> 4), usize::from(sizes[0] & 15));
    let (base_size, index_size) = (usize::from(sizes[1] >> 4), usize::from(sizes[1] & 15));
    let number = |at: usize, size: usize| -> Option<usize> {
        match size {
            0 => Some(0),
            4 => usize::try_from(be32(iloc, at)?).ok(),
            8 => usize::try_from(be64(iloc, at)?).ok(),
            _ => None,
        }
    };
    let (count, mut at) = if version < 2 {
        (usize::from(be16(iloc, 6)?), 8)
    } else {
        (usize::try_from(be32(iloc, 6)?).ok()?, 10)
    };
    for _ in 0..count {
        let id = if version < 2 {
            at += 2;
            u32::from(be16(iloc, at - 2)?)
        } else {
            at += 4;
            be32(iloc, at - 4)?
        };
        // Versions 1 and 2 say where offsets count from: 0 the file, 1 the `idat` box.
        let method = if version == 0 {
            0
        } else {
            at += 2;
            be16(iloc, at - 2)? & 15
        };
        at += 2; // data reference index
        let base = number(at, base_size)?;
        at += base_size;
        let extents = usize::from(be16(iloc, at)?);
        at += 2;
        let mut data = Vec::new();
        for _ in 0..extents {
            if version > 0 {
                at += index_size;
            }
            let offset = base.checked_add(number(at, offset_size)?)?;
            let length = number(at + offset_size, length_size)?;
            at += offset_size + length_size;
            if id == wanted {
                let source = match method {
                    0 => file,
                    1 => idat?,
                    _ => return None,
                };
                data.extend_from_slice(source.get(offset..offset.checked_add(length)?)?);
            }
        }
        if id == wanted {
            return Some(data);
        }
    }
    None
}

fn icc_payload(colr: &[u8]) -> Option<Vec<u8>> {
    let kind = colr.get(0..4)?;
    (kind == b"prof" || kind == b"rICC").then(|| colr[4..].to_vec())
}

/// `iref`: the (from item, to item) pairs of its references of one type, in file order:
/// `auxl` from an auxiliary picture to its main one, `dimg` from a derived item to its sources.
fn references(payload: &[u8], kind: [u8; 4]) -> Option<Vec<(u32, u32)>> {
    let wide = *payload.first()? != 0; // version 1: 32-bit item IDs
    let id = |at: usize| {
        if wide {
            be32(payload, at)
        } else {
            be16(payload, at).map(u32::from)
        }
    };
    let width = if wide { 4 } else { 2 };
    let mut pairs = Vec::new();
    for reference in boxes(payload.get(4..)?) {
        if reference.kind != kind {
            continue;
        }
        let at = offset_in(payload, reference.payload)?;
        let from = id(at)?;
        let count = be16(payload, at + width)?;
        for i in 0..usize::from(count) {
            pairs.push((from, id(at + width + 2 + i * width)?));
        }
    }
    Some(pairs)
}

/// `ipma`: for each item, the 1-based indexes of its properties in `ipco`.
fn parse_ipma(payload: &[u8]) -> Option<Vec<(u32, Vec<u16>)>> {
    let version = *payload.first()?;
    let wide_index = payload.get(3)? & 1 == 1; // flags bit 0
    let count = be32(payload, 4)?;
    let mut at = 8;
    let mut items = Vec::new();
    for _ in 0..count {
        let item = if version < 1 {
            let id = u32::from(be16(payload, at)?);
            at += 2;
            id
        } else {
            let id = be32(payload, at)?;
            at += 4;
            id
        };
        let n = *payload.get(at)?;
        at += 1;
        let mut indexes = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            if wide_index {
                indexes.push(be16(payload, at)? & 0x7fff);
                at += 2;
            } else {
                indexes.push(u16::from(*payload.get(at)? & 0x7f));
                at += 1;
            }
        }
        items.push((item, indexes));
    }
    Some(items)
}

/// One ISO-BMFF box: its type and payload (after the header).
#[derive(Debug, Clone, Copy)]
struct Bx<'a> {
    kind: [u8; 4],
    /// Size of the box header: 8, or 16 with a 64-bit size.
    header: usize,
    payload: &'a [u8],
}

/// Adds an ICC profile to a HEIF/AVIF file: a `colr` box of type `prof` in `ipco`, associated
/// with the primary item, and `iloc` offsets moved by the bytes this adds before the image data.
/// Returns `None` when the file's structure is not one this understands.
pub fn embed_icc(file: &[u8], icc: &[u8]) -> Option<Vec<u8>> {
    let top: Vec<Bx> = boxes(file).collect();
    if top
        .iter()
        .map(|b| b.header + b.payload.len())
        .sum::<usize>()
        != file.len()
    {
        return None;
    }
    let meta = top.iter().find(|b| &b.kind == b"meta")?;
    let meta_end = offset_in(file, meta.payload)? + meta.payload.len();
    let (meta_head, meta_children) = meta.payload.split_at_checked(4)?;
    let children: Vec<Bx> = boxes(meta_children).collect();
    let iprp = children.iter().find(|b| &b.kind == b"iprp")?;
    let parts: Vec<Bx> = boxes(iprp.payload).collect();
    // Rewritten boxes get 8-byte headers, so only the added bytes move the image data.
    if [meta, iprp]
        .into_iter()
        .chain(&children)
        .chain(&parts)
        .any(|b| b.header != 8)
    {
        return None;
    }

    let pitm = children.iter().find(|b| &b.kind == b"pitm")?;
    let primary = match *pitm.payload.first()? {
        0 => u32::from(be16(pitm.payload, 4)?),
        _ => be32(pitm.payload, 4)?,
    };

    // New iprp: the profile appended to ipco, and the primary item associated with it.
    let ipco = parts.iter().find(|b| &b.kind == b"ipco")?;
    let index = u16::try_from(boxes(ipco.payload).count() + 1).ok()?;
    let colr = make_box(*b"colr", &[&b"prof"[..], icc].concat())?;
    let mut new_iprp = Vec::new();
    for part in &parts {
        let payload = match &part.kind {
            b"ipco" => [part.payload, &colr].concat(),
            b"ipma" => associate(part.payload, primary, index)?,
            _ => part.payload.to_vec(),
        };
        new_iprp.extend(make_box(part.kind, &payload)?);
    }
    let new_iprp = make_box(*b"iprp", &new_iprp)?;
    let shift = new_iprp
        .len()
        .checked_sub(iprp.header + iprp.payload.len())?;

    let mut new_meta = meta_head.to_vec();
    for child in &children {
        match &child.kind {
            b"iprp" => new_meta.extend_from_slice(&new_iprp),
            b"iloc" => new_meta.extend(make_box(
                *b"iloc",
                &shift_iloc(child.payload, meta_end, shift)?,
            )?),
            _ => new_meta.extend(make_box(child.kind, child.payload)?),
        }
    }
    let new_meta = make_box(*b"meta", &new_meta)?;

    let mut out = Vec::with_capacity(file.len() + shift);
    for b in &top {
        if &b.kind == b"meta" {
            out.extend_from_slice(&new_meta);
        } else {
            let start = offset_in(file, b.payload)? - b.header;
            out.extend_from_slice(&file[start..start + b.header + b.payload.len()]);
        }
    }
    Some(out)
}

/// Adds an XMP packet to a HEIF/AVIF file, the way the format stores one: an item of type
/// `mime` with XMP's content type. Returns `None` when the file's structure is not one this
/// understands.
pub fn embed_xmp(file: &[u8], xmp: &[u8]) -> Option<Vec<u8>> {
    add_item(file, b"mime\0application/rdf+xml\0", xmp)
}

/// Adds an EXIF block to a HEIF/AVIF file: an item of type `Exif`, whose data starts with the
/// offset of the block in it (none). Returns `None` when the file's structure is not one this
/// understands.
pub fn embed_exif(file: &[u8], exif: &[u8]) -> Option<Vec<u8>> {
    add_item(file, b"Exif\0", &[&[0; 4][..], exif].concat())
}

/// Adds a metadata item to a HEIF/AVIF file: listed with `kind` (its type, its name, and for a
/// `mime` item its content type), describing the primary item (`cdsc`), with its data in one
/// piece in a box of its own at the end of the file.
fn add_item(file: &[u8], kind: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let top: Vec<Bx> = boxes(file).collect();
    let whole: usize = top.iter().map(|b| b.header + b.payload.len()).sum();
    if whole != file.len() {
        return None;
    }
    let meta = top.iter().find(|b| &b.kind == b"meta")?;
    let meta_end = offset_in(file, meta.payload)? + meta.payload.len();
    let (meta_head, meta_children) = meta.payload.split_at_checked(4)?;
    let children: Vec<Bx> = boxes(meta_children).collect();
    // Rewritten boxes get 8-byte headers, so only the added bytes move the image data.
    if std::iter::once(meta)
        .chain(&children)
        .any(|b| b.header != 8)
    {
        return None;
    }
    let child = |kind: &[u8; 4]| children.iter().find(|b| &b.kind == kind);
    let pitm = child(b"pitm")?;
    let primary = match *pitm.payload.first()? {
        0 => u32::from(be16(pitm.payload, 4)?),
        _ => be32(pitm.payload, 4)?,
    };
    let (item, new_infos) = listed(child(b"iinf")?.payload, primary, kind)?;
    let old_references = child(b"iref").map(|b| b.payload);
    let new_references = describing(old_references, item, primary)?;
    let locations = child(b"iloc")?.payload;
    // What the three boxes grow by, and a header for the reference box when there was none.
    let added = new_infos.len() - child(b"iinf")?.payload.len()
        + location_entry(locations, item, 0, 0)?.len()
        + new_references.len()
        - old_references.map_or(0, <[u8]>::len)
        + if old_references.is_none() { 8 } else { 0 };
    // The data goes after everything else, in a box of its own.
    let data_at = file.len() + added + 8;
    let mut new_locations = shift_iloc(locations, meta_end, added)?;
    if *locations.first()? < 2 {
        let count = be16(locations, 6)?.checked_add(1)?;
        new_locations[6..8].copy_from_slice(&count.to_be_bytes());
    } else {
        let count = be32(locations, 6)?.checked_add(1)?;
        new_locations[6..10].copy_from_slice(&count.to_be_bytes());
    }
    new_locations.extend(location_entry(locations, item, data_at, data.len())?);

    let mut new_meta = meta_head.to_vec();
    for child in &children {
        let payload = match &child.kind {
            b"iinf" => &new_infos,
            b"iref" => &new_references,
            b"iloc" => &new_locations,
            _ => child.payload,
        };
        new_meta.extend(make_box(child.kind, payload)?);
    }
    if old_references.is_none() {
        new_meta.extend(make_box(*b"iref", &new_references)?);
    }
    let new_meta = make_box(*b"meta", &new_meta)?;
    if new_meta.len() != meta.header + meta.payload.len() + added {
        return None;
    }

    let mut out = Vec::with_capacity(file.len() + added + 8 + data.len());
    for b in &top {
        if &b.kind == b"meta" {
            out.extend_from_slice(&new_meta);
        } else {
            let start = offset_in(file, b.payload)? - b.header;
            out.extend_from_slice(&file[start..start + b.header + b.payload.len()]);
        }
    }
    out.extend(make_box(*b"mdat", data)?);
    Some(out)
}

/// `iinf` with one more item, numbered after the highest there is: the new item's number, and
/// the new box content.
fn listed(infos: &[u8], primary: u32, kind: &[u8]) -> Option<(u16, Vec<u8>)> {
    let wide_count = *infos.first()? != 0;
    let entries = infos.get(if wide_count { 8 } else { 6 }..)?;
    let highest = boxes(entries)
        .filter(|b| &b.kind == b"infe")
        .filter_map(|b| match b.payload.first() {
            Some(2) => be16(b.payload, 4).map(u32::from),
            Some(3) => be32(b.payload, 4),
            _ => None,
        })
        .max()?;
    let item = u16::try_from(highest.max(primary).checked_add(1)?).ok()?;
    let info = make_box(
        *b"infe",
        &[&[2, 0, 0, 0][..], &item.to_be_bytes(), &[0, 0], kind].concat(),
    )?;
    let mut new_infos = infos.to_vec();
    if wide_count {
        let count = be32(infos, 4)?.checked_add(1)?;
        new_infos[4..8].copy_from_slice(&count.to_be_bytes());
    } else {
        let count = be16(infos, 4)?.checked_add(1)?;
        new_infos[4..6].copy_from_slice(&count.to_be_bytes());
    }
    new_infos.extend_from_slice(&info);
    Some((item, new_infos))
}

/// `iref` with one more reference: `item` describes the primary item. Without an `iref` box
/// so far, the content of a new one.
fn describing(references: Option<&[u8]>, item: u16, primary: u32) -> Option<Vec<u8>> {
    let wide_ids = references.is_some_and(|payload| payload.first() != Some(&0));
    let ids = if wide_ids {
        let item = u32::from(item).to_be_bytes();
        [&item[..], &[0, 1], &primary.to_be_bytes()].concat()
    } else {
        let primary = u16::try_from(primary).ok()?;
        [&item.to_be_bytes()[..], &[0, 1], &primary.to_be_bytes()].concat()
    };
    let reference = make_box(*b"cdsc", &ids)?;
    Some([references.unwrap_or(&[0, 0, 0, 0]), &reference].concat())
}

/// An `iloc` entry for `item`, in the layout the box gives its entries: one extent of
/// `length` bytes at `offset` in the file.
fn location_entry(locations: &[u8], item: u16, offset: usize, length: usize) -> Option<Vec<u8>> {
    let version = *locations.first()?;
    let sizes = locations.get(4..6)?;
    let (offset_size, length_size) = (usize::from(sizes[0] >> 4), usize::from(sizes[0] & 15));
    let (base_size, index_size) = (usize::from(sizes[1] >> 4), usize::from(sizes[1] & 15));
    let field = |value: usize, size: usize| -> Option<Vec<u8>> {
        match size {
            4 => Some(u32::try_from(value).ok()?.to_be_bytes().to_vec()),
            8 => Some(u64::try_from(value).ok()?.to_be_bytes().to_vec()),
            _ => None,
        }
    };
    let mut entry = if version < 2 {
        item.to_be_bytes().to_vec()
    } else {
        u32::from(item).to_be_bytes().to_vec()
    };
    if version > 0 {
        entry.extend([0, 0]); // the offset counts from the start of the file
    }
    entry.extend([0, 0]); // the data is in this file
    entry.extend(vec![0; base_size]);
    entry.extend([0, 1]); // one extent
    if version > 0 {
        entry.extend(vec![0; index_size]);
    }
    entry.extend(field(offset, offset_size)?);
    entry.extend(field(length, length_size)?);
    Some(entry)
}

/// Where `part` (a subslice of `file`) starts in `file`.
fn offset_in(file: &[u8], part: &[u8]) -> Option<usize> {
    (part.as_ptr() as usize).checked_sub(file.as_ptr() as usize)
}

/// A box with a 32-bit size header.
fn make_box(kind: [u8; 4], payload: &[u8]) -> Option<Vec<u8>> {
    let size = u32::try_from(payload.len() + 8).ok()?;
    Some([&size.to_be_bytes()[..], &kind, payload].concat())
}

/// `ipma` with one more (non-essential) property index for `item`, everything else unchanged.
fn associate(payload: &[u8], item: u32, index: u16) -> Option<Vec<u8>> {
    let version = *payload.first()?;
    let wide_index = payload.get(3)? & 1 == 1;
    if (!wide_index && index > 0x7f) || index > 0x7fff {
        return None;
    }
    let count = be32(payload, 4)?;
    let mut out = payload.get(..8)?.to_vec();
    let mut at = 8;
    let mut found = false;
    for _ in 0..count {
        let id_len = if version < 1 { 2 } else { 4 };
        let id = if version < 1 {
            u32::from(be16(payload, at)?)
        } else {
            be32(payload, at)?
        };
        let n = *payload.get(at + id_len)?;
        let entries_len = usize::from(n) * if wide_index { 2 } else { 1 };
        let entries = payload.get(at + id_len + 1..at + id_len + 1 + entries_len)?;
        out.extend_from_slice(&payload[at..at + id_len]);
        if id == item {
            found = true;
            out.push(n.checked_add(1)?);
            out.extend_from_slice(entries);
            if wide_index {
                out.extend_from_slice(&index.to_be_bytes());
            } else {
                out.push(u8::try_from(index).ok()?);
            }
        } else {
            out.push(n);
            out.extend_from_slice(entries);
        }
        at += id_len + 1 + entries_len;
    }
    (found && at == payload.len()).then_some(out)
}

/// `iloc` with every file offset at or past `from` moved forward by `shift` bytes.
fn shift_iloc(payload: &[u8], from: usize, shift: usize) -> Option<Vec<u8>> {
    let mut out = payload.to_vec();
    let version = *payload.first()?;
    let sizes = be16(payload, 4)?;
    let offset_size = usize::from(sizes >> 12);
    let length_size = usize::from((sizes >> 8) & 0xf);
    let base_offset_size = usize::from((sizes >> 4) & 0xf);
    let index_size = if version >= 1 {
        usize::from(sizes & 0xf)
    } else {
        0
    };
    let (count, mut at) = if version < 2 {
        (u32::from(be16(payload, 6)?), 8)
    } else {
        (be32(payload, 6)?, 10)
    };
    // Rewrites the `width`-byte offset at `at` in place when it points past the shifted bytes.
    let bump = |out: &mut Vec<u8>, at: usize, width: usize| -> Option<()> {
        if width == 0 {
            return Some(());
        }
        let field = out.get_mut(at..at + width)?;
        let value = field.iter().fold(0u64, |v, b| v << 8 | u64::from(*b));
        if value >= u64::try_from(from).ok()? {
            let moved = value.checked_add(u64::try_from(shift).ok()?)?;
            if width < 8 && moved >> (8 * width) != 0 {
                return None;
            }
            field.copy_from_slice(&moved.to_be_bytes()[8 - width..]);
        }
        Some(())
    };
    for _ in 0..count {
        at += if version < 2 { 2 } else { 4 }; // item ID
        let mut file_offsets = true;
        if version >= 1 {
            // Construction method 0 (the low 4 bits): offsets into the file.
            file_offsets = be16(payload, at)?.trailing_zeros() >= 4;
            at += 2;
        }
        at += 2; // data reference index
        let base_offset = at;
        at += base_offset_size;
        let extents = be16(payload, at)?;
        at += 2;
        let base = payload.get(base_offset..at - 2)?;
        let has_base = base.iter().any(|b| *b != 0);
        if file_offsets && has_base {
            bump(&mut out, base_offset, base_offset_size)?;
        }
        for _ in 0..extents {
            at += index_size;
            if file_offsets && !has_base {
                bump(&mut out, at, offset_size)?;
            }
            at += offset_size + length_size;
        }
    }
    (at == payload.len()).then_some(out)
}

/// Iterates over the boxes in `data`, stopping at the first malformed one.
fn boxes(data: &[u8]) -> impl Iterator<Item = Bx<'_>> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let size = usize::try_from(be32(data, at)?).ok()?;
        let kind: [u8; 4] = data.get(at + 4..at + 8)?.try_into().ok()?;
        let (header, size) = match size {
            0 => (8, data.len() - at),
            1 => (16, usize::try_from(be64(data, at + 8)?).ok()?),
            n => (8, n),
        };
        let payload = data.get(at + header..at.checked_add(size)?)?;
        at += size;
        Some(Bx {
            kind,
            header,
            payload,
        })
    })
}

fn be16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn be64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

#[cfg(test)]
#[allow(clippy::trivially_copy_pass_by_ref)] // `bx(b"ftyp", …)` reads like the spec
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(payload.len() + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    /// A minimal HEIF `meta` box: primary item 1 with properties 1 (colr), 2 (irot), 3 (imir);
    /// item 2 (a tile) with property 4 (another irot that must be ignored).
    fn sample() -> Vec<u8> {
        let mut colr = b"prof".to_vec();
        colr.extend_from_slice(b"ICC-DATA");
        let ipco = [
            bx(b"colr", &colr),
            bx(b"irot", &[1]),
            bx(b"imir", &[1]),
            bx(b"irot", &[2]),
        ]
        .concat();
        let ipma = [
            vec![0, 0, 0, 0], // version 0, flags 0
            2u32.to_be_bytes().to_vec(),
            vec![0, 1, 3, 0x81, 2, 3], // item 1: colr (essential), irot, imir
            vec![0, 2, 1, 4],          // item 2: irot
        ]
        .concat();
        let iprp = bx(b"iprp", &[bx(b"ipco", &ipco), bx(b"ipma", &ipma)].concat());
        let pitm = bx(b"pitm", &[0, 0, 0, 0, 0, 1]);
        let meta = bx(b"meta", &[vec![0, 0, 0, 0], pitm, iprp].concat());
        [bx(b"ftyp", b"heic"), meta, bx(b"mdat", &[0; 16])].concat()
    }

    #[test]
    fn reads_primary_item_properties_in_order() {
        let properties = read_properties(&sample());
        assert_eq!(properties.icc.as_deref(), Some(&b"ICC-DATA"[..]));
        assert_eq!(
            properties.transforms,
            [
                Transform::Rotate { quarter_turns: 1 },
                Transform::FlipHorizontal
            ]
        );
    }

    /// The (offset, length) extents of every item in a version 0 or 1 `iloc` without base offsets,
    /// as ravif writes it.
    fn extents(file: &[u8]) -> Vec<(usize, usize)> {
        let meta = boxes(file).find(|b| &b.kind == b"meta").unwrap();
        let iloc = boxes(&meta.payload[4..])
            .find(|b| &b.kind == b"iloc")
            .unwrap()
            .payload;
        let sizes = be16(iloc, 4).unwrap();
        let (offset_size, length_size) =
            (usize::from(sizes >> 12), usize::from((sizes >> 8) & 0xf));
        assert_eq!(sizes & 0xf0, 0, "no base offsets");
        let read = |at: usize, width: usize| {
            iloc[at..at + width]
                .iter()
                .fold(0usize, |v, b| v << 8 | usize::from(*b))
        };
        let mut at = 8;
        let mut out = Vec::new();
        for _ in 0..be16(iloc, 6).unwrap() {
            at += 2 + if iloc[0] == 1 { 2 } else { 0 } + 2; // item ID, method, data reference
            let count = be16(iloc, at).unwrap();
            at += 2;
            for _ in 0..count {
                out.push((read(at, offset_size), read(at + offset_size, length_size)));
                at += offset_size + length_size;
            }
        }
        out
    }

    #[test]
    fn embeds_an_icc_profile_into_an_avif_file() {
        // A real encoder output, with an alpha item, so both images must still be found.
        let pixels: Vec<ravif::RGBA8> = (0..64u8)
            .map(|i| ravif::RGBA8::new(i * 4, 255 - i * 4, 128, i * 4))
            .collect();
        let plain = ravif::Encoder::new()
            .with_speed(10)
            .encode_rgba(ravif::Img::new(pixels.as_slice(), 8, 8))
            .unwrap()
            .avif_file;
        assert_eq!(read_properties(&plain).icc, None);
        let profile = b"ICC-PROFILE-BYTES".repeat(40);
        let tagged = embed_icc(&plain, &profile).unwrap();
        assert_eq!(read_properties(&tagged).icc.as_deref(), Some(&profile[..]));

        let (before, after) = (extents(&plain), extents(&tagged));
        assert_eq!(before.len(), 2, "color and alpha");
        for ((old, len), (new, new_len)) in before.into_iter().zip(after) {
            assert_eq!(len, new_len);
            assert_eq!(plain[old..old + len], tagged[new..new + len]);
        }
    }

    #[test]
    fn rejects_files_it_cannot_tag() {
        assert_eq!(embed_icc(b"", b"icc"), None);
        assert_eq!(embed_icc(&sample()[..40], b"icc"), None);
        // No iloc is fine (nothing to move), but the primary item must have an association.
        let tagged = embed_icc(&sample(), b"NEW").unwrap();
        // The original profile is property 1 and comes first, so it still wins.
        assert_eq!(
            read_properties(&tagged).icc.as_deref(),
            Some(&b"ICC-DATA"[..])
        );
    }

    #[test]
    fn moves_base_offsets_and_extents_past_the_insertion() {
        // Version 1, offset/length/base sizes 4/4/4, index size 0; two items.
        let mut iloc = vec![1, 0, 0, 0, 0x44, 0x40, 0, 2];
        // Item 1: file offsets, base 1000, one extent (offset 0, length 10).
        iloc.extend([
            0, 1, 0, 0, 0, 0, 0, 0, 0x03, 0xe8, 0, 1, 0, 0, 0, 0, 0, 0, 0, 10,
        ]);
        // Item 2: idat (construction method 1) offset 5: never moved.
        iloc.extend([0, 2, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0, 3]);
        let moved = shift_iloc(&iloc, 900, 7).unwrap();
        assert_eq!(&moved[14..18], 1007u32.to_be_bytes());
        assert_eq!(moved[18..], iloc[18..]);
        // Offsets before the insertion point stay.
        assert_eq!(shift_iloc(&iloc, 2000, 7).unwrap(), iloc);
        // An offset that would no longer fit its field is an error, not a wraparound.
        assert_eq!(shift_iloc(&iloc, 0, u32::MAX as usize), None);
    }

    /// Primary item 1 with an alpha plane (item 2) and an HDR gain map (item 3).
    fn sample_with_auxiliary(alpha_linked: bool) -> Vec<u8> {
        let aux_c = |urn: &[u8]| bx(b"auxC", &[&[0, 0, 0, 0][..], urn, &[0]].concat());
        let ipco = [
            bx(b"colr", b"profICC"),
            aux_c(b"urn:mpeg:hevc:2015:auxid:1"),
            aux_c(b"urn:com:apple:photo:2020:aux:hdrgainmap"),
        ]
        .concat();
        let ipma = [
            vec![0, 0, 0, 0],
            3u32.to_be_bytes().to_vec(),
            vec![0, 1, 1, 1],
            vec![0, 2, 1, 2],
            vec![0, 3, 1, 3],
        ]
        .concat();
        let iprp = bx(b"iprp", &[bx(b"ipco", &ipco), bx(b"ipma", &ipma)].concat());
        let mut references = vec![bx(b"auxl", &[0, 3, 0, 1, 0, 1])];
        if alpha_linked {
            references.push(bx(b"auxl", &[0, 2, 0, 1, 0, 1]));
        }
        references.push(bx(b"dimg", &[0, 1, 0, 1, 0, 4]));
        let iref = bx(b"iref", &[vec![0, 0, 0, 0], references.concat()].concat());
        let pitm = bx(b"pitm", &[0, 0, 0, 0, 0, 1]);
        let meta = bx(b"meta", &[vec![0, 0, 0, 0], pitm, iref, iprp].concat());
        [bx(b"ftyp", b"heic"), meta].concat()
    }

    #[test]
    fn the_shown_part_of_a_coded_picture_is_found() {
        let aperture = |numbers: [i32; 8]| {
            let payload: Vec<u8> = numbers.iter().flat_map(|n| n.to_be_bytes()).collect();
            CleanAperture::of(&payload)
        };
        // An iPhone's gain map: 425 rows of 426 coded, moved up by half a row from the middle.
        let top = aperture([756, 1, 425, 1, 0, 1, -4_194_304, 8_388_608]).unwrap();
        assert_eq!(top.within((756, 426)), Some((0, 0, 756, 425)));
        // In the middle, and moved right and down from it.
        let middle = aperture([100, 1, 50, 1, 0, 1, 0, 1]).unwrap();
        assert_eq!(middle.within((120, 60)), Some((10, 5, 100, 50)));
        let moved = aperture([200, 2, 50, 1, 6, 1, 10, 2]).unwrap();
        assert_eq!(moved.within((120, 60)), Some((16, 10, 100, 50)));
        // Not inside the picture, not whole pixels, or not a fraction at all.
        assert_eq!(middle.within((90, 60)), None);
        assert_eq!(moved.within((120, 55)), None);
        assert_eq!(aperture([101, 2, 50, 1, 0, 1, 0, 1]), None);
        assert_eq!(aperture([100, 0, 50, 1, 0, 1, 0, 1]), None);
        assert_eq!(CleanAperture::of(&[0; 12]), None);
    }

    #[test]
    fn finds_an_hdr_gain_map() {
        // As iPhones store it: an auxiliary image of the photo, marked as a gain map.
        assert!(read_properties(&sample_with_auxiliary(true)).gain_map);
        assert!(read_properties(&sample_with_auxiliary(false)).gain_map);
        assert!(!read_properties(&sample()).gain_map);
        // As ISO 21496-1 stores it (newer phones, AVIF): an item of type `tmap` that says how
        // the gain map is applied.
        let item = |id: u8, kind: &[u8; 4]| {
            bx(
                b"infe",
                &[&[2, 0, 0, 0, 0, id, 0, 0][..], kind, &[0]].concat(),
            )
        };
        let with_items = |items: &[Vec<u8>]| {
            let count = u16::try_from(items.len()).unwrap().to_be_bytes();
            let iinf = bx(
                b"iinf",
                &[&[0, 0, 0, 0][..], &count, &items.concat()].concat(),
            );
            let pitm = bx(b"pitm", &[0, 0, 0, 0, 0, 1]);
            let meta = bx(b"meta", &[vec![0, 0, 0, 0], pitm, iinf].concat());
            [bx(b"ftyp", b"avif"), meta].concat()
        };
        let iso = with_items(&[item(1, b"av01"), item(2, b"av01"), item(3, b"tmap")]);
        assert!(read_properties(&iso).gain_map);
        let plain = with_items(&[item(1, b"av01"), item(2, b"Exif")]);
        assert!(!read_properties(&plain).gain_map);
    }

    #[test]
    fn finds_the_alpha_plane_but_not_other_auxiliary_images() {
        let properties = read_properties(&sample_with_auxiliary(true));
        assert_eq!((properties.primary, properties.alpha), (Some(1), Some(2)));
        let gain_map_only = read_properties(&sample_with_auxiliary(false));
        assert_eq!(gain_map_only.alpha, None);
        assert_eq!(read_properties(&sample()).alpha, None);
    }

    #[test]
    fn tiles_refer_to_streams_by_position_in_their_group() {
        // FFprobe numbers a grid's tiles within the group: the alpha grid's tile 0 is stream 2.
        let group: ProbeGroup = serde_json::from_str(
            r#"{"id": "0xe", "type": "Tile Grid", "streams": [{"index": 2}, {"index": 3}],
                "components": [{"width": 900, "height": 400, "subcomponents": [
                  {"stream_index": 0, "tile_horizontal_offset": 0, "tile_vertical_offset": 0},
                  {"stream_index": 1, "tile_horizontal_offset": 512, "tile_vertical_offset": 0}]}]}"#,
        )
        .unwrap();
        assert_eq!(item_id(group.id.as_ref()), Some(14));
        assert_eq!(
            grid_filter(&group.grid().unwrap(), "alpha"),
            "[0:2][0:3]xstack=inputs=2:layout=0_0|512_0:fill=black,crop=900:400:0:0:exact=1[alpha]"
        );
    }

    #[test]
    fn malformed_files_have_no_properties() {
        assert_eq!(read_properties(b""), Properties::default());
        assert_eq!(read_properties(&sample()[..40]), Properties::default());
        let mut lying = sample();
        lying[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(read_properties(&lying), Properties::default());
    }

    #[test]
    fn transforms_match_heif_semantics() {
        // 2×1 image: left pixel red, right pixel blue.
        let mut img = image::RgbImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgb([255, 0, 0]));
        img.put_pixel(1, 0, image::Rgb([0, 0, 255]));
        let img = DynamicImage::ImageRgb8(img);
        // Counterclockwise quarter turn: the right (blue) pixel ends up on top.
        let turned = Transform::Rotate { quarter_turns: 1 }
            .apply(img.clone())
            .to_rgb8();
        assert_eq!(turned.dimensions(), (1, 2));
        assert_eq!(turned.get_pixel(0, 0).0, [0, 0, 255]);
        let mirrored = Transform::FlipHorizontal.apply(img).to_rgb8();
        assert_eq!(mirrored.get_pixel(0, 0).0, [0, 0, 255]);
    }

    #[test]
    fn grid_filter_stitches_and_crops() {
        let grid = TileGrid {
            width: 1000,
            height: 600,
            horizontal_offset: 0,
            vertical_offset: 0,
            subcomponents: vec![
                Tile {
                    stream_index: 0,
                    x: 0,
                    y: 0,
                },
                Tile {
                    stream_index: 1,
                    x: 512,
                    y: 0,
                },
            ],
        };
        assert_eq!(
            grid_filter(&grid, "out"),
            "[0:0][0:1]xstack=inputs=2:layout=0_0|512_0:fill=black,crop=1000:600:0:0:exact=1[out]"
        );
    }
}
