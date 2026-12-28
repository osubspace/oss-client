//! Loads the Continuum graphics the game draws into one texture atlas.

use std::collections::HashMap;

use oss_assets::{AssetDirs, Image, decode_image};

use crate::gfx::{AtlasBuilder, Region};

/// The atlas's width, and the most it may be tall. Every stock Continuum sheet
/// fits comfortably; it is made only as tall as the sheets given it need
/// (`AtlasBuilder::into_pixels`).
const ATLAS_SIZE: u32 = 4096;

/// Tileset grid: 19×10 tiles of 16×16 pixels (ids 1..=190).
pub const TILESET_COLUMNS: u32 = 19;

/// Atlas regions for every sheet. Missing optional sheets are empty regions and simply
/// don't draw.
#[derive(Debug, Default, Clone)]
pub struct Art {
    pub white: Region,
    pub tiles: Region,
    pub ships: Region,
    pub bullets: Region,
    pub bombs: Region,
    pub mines: Region,
    pub explode0: Region,
    pub explode1: Region,
    pub explode2: Region,
    pub warp: Region,
    pub exhaust: Region,
    pub over1: Region,
    pub over2: Region,
    pub over3: Region,
    pub over4: Region,
    pub over5: Region,
    pub goal: Region,
    pub flag: Region,
    pub hlthbar: Region,
    pub gradient: Region,
    pub engyfont: Region,
    pub tallfont: Region,
    /// `colors.bm2`: Continuum's UI palette, one colour per row and 128 columns of
    /// animation. Rows 1-3 are the three plies of a panel border and row 16 is the
    /// panel fill, which is what gives every box in the game its look.
    pub colors: Region,
    pub prizes: Region,
    pub shrapnel: Region,
    pub wall: Region,
    pub warppnt: Region,
    pub repel: Region,
    pub shield: Region,
    pub superpower: Region,
    pub icons: Region,
    pub icondoor: Region,
    pub empburst: Region,
    pub rocket: Region,
    /// The gun a turret is drawn as, on its host: 40 directions.
    pub turret: Region,
    /// Your own, inside the ring that shows where it points.
    pub turret_sight: Region,
    /// Powerball: normal, phased and trail frames, a third each.
    pub powerb: Region,
    /// Per-ship replacement sheets from LVZ files (`ship1`..`ship8`): region and
    /// frame side (40 square frames).
    pub ship_sheets: [Option<(Region, u32)>; 8],
}

/// Sheets an LVZ file can replace, by file name without extension (lowercase),
/// besides `ship1`..`ship8`. Mirrors the graphics nullspace lets zones override.
pub const OVERRIDABLE: &[&str] = &[
    "ships", "bullets", "bombs", "mines", "explode0", "explode1", "explode2", "warp", "exhaust",
    "goal", "flag", "prizes", "shrapnel", "warppnt", "repel", "shield", "super", "empburst",
    "rocket", "powerb", "over1", "over2", "over3", "over4", "over5", "wall", "gradient", "turret",
    "turret2",
];

/// Whether an LVZ file named `stem` (no extension, lowercase) replaces a standard sheet.
pub fn is_overridable(stem: &str) -> bool {
    OVERRIDABLE.contains(&stem)
        || stem
            .strip_prefix("ship")
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=8).contains(&n))
}

impl Art {
    /// Region for tile id `id` (1..=190) in the tileset.
    pub fn tile(&self, id: u8) -> Region {
        self.tiles.frame(16, 16, id.saturating_sub(1) as u32)
    }

    /// Ship sprite for ship type `kind` (0..8) facing `direction` (0..40).
    pub fn ship(&self, kind: u8, direction: u8) -> Region {
        if let Some(Some((sheet, side))) = self.ship_sheets.get(kind as usize) {
            return sheet.frame(*side, *side, direction as u32 % 40);
        }
        self.ships
            .frame(36, 36, kind as u32 * 40 + direction as u32 % 40)
    }

    /// A turret facing `direction` (0..40), and `sighted` in its ring; `None`
    /// where the art has no such sheet.
    pub fn turret(&self, sighted: bool, direction: u8) -> Option<Region> {
        let (sheet, side) = if sighted {
            (self.turret_sight, 40)
        } else {
            (self.turret, 16)
        };
        (sheet.frame_count(side, side) >= 40)
            .then(|| sheet.frame(side, side, direction as u32 % 40))
    }
}

/// Picks the frame of a looping animation of `count` frames lasting `duration` seconds.
pub fn anim_frame(
    sheet: Region,
    fw: u32,
    fh: u32,
    first: u32,
    count: u32,
    duration: f32,
    t: f32,
) -> Region {
    if count == 0 || duration <= 0.0 {
        return sheet.frame(fw, fh, first);
    }
    let phase = (t / duration).rem_euclid(1.0);
    let i = ((phase * count as f32) as u32).min(count - 1);
    sheet.frame(fw, fh, first + i)
}

/// Picks the frame of a one-shot animation; `None` once it has finished.
pub fn once_frame(sheet: Region, fw: u32, fh: u32, duration: f32, t: f32) -> Option<Region> {
    let count = sheet.frame_count(fw, fh);
    if t < 0.0 || t >= duration || count == 0 {
        return None;
    }
    let i = ((t / duration * count as f32) as u32).min(count - 1);
    Some(sheet.frame(fw, fh, i))
}

/// Prepares a tileset image: black is transparent only in fly-over/under and later
/// tiles (ids 173+), matching Continuum, so walls stay opaque.
pub fn prepare_tileset(mut img: Image) -> Image {
    let w = img.width;
    for id in 173u32..=190 {
        let i = id - 1;
        let (tx, ty) = ((i % TILESET_COLUMNS) * 16, (i / TILESET_COLUMNS) * 16);
        for y in ty..(ty + 16).min(img.height) {
            for x in tx..(tx + 16).min(w) {
                let p = ((y * w + x) * 4) as usize;
                if img.rgba[p] == 0 && img.rgba[p + 1] == 0 && img.rgba[p + 2] == 0 {
                    img.rgba[p + 3] = 0;
                }
            }
        }
    }
    img
}

/// The art, the atlas's width and height, and its pixels.
pub type Loaded = (Art, (u32, u32), Vec<u8>);

/// Builds the atlas. `level_tileset` is the `.lvl`'s embedded BMP, if any; otherwise
/// the install's `tiles.bm2` is used.
pub fn load(dir: &AssetDirs, level_tileset: Option<&[u8]>) -> Result<Loaded, String> {
    load_with(dir, level_tileset, &HashMap::new())
}

/// [`load`] with sheets replaced by `overrides` (keyed by lowercase name without
/// extension, as in [`OVERRIDABLE`] and `ship1`..`ship8`; already colour-keyed).
pub fn load_with(
    dir: &AssetDirs,
    level_tileset: Option<&[u8]>,
    overrides: &HashMap<String, Image>,
) -> Result<Loaded, String> {
    load_as(dir, level_tileset, overrides, true)
}

/// The sheets read from the install, in the order they are packed, after the
/// tileset. Read ahead by [`load_as`]; one left out of this list is merely
/// read in its turn.
const STOCK: &[&str] = &[
    "colors", "ships", "bullets", "bombs", "mines", "explode0", "explode1", "explode2", "warp",
    "exhaust", "over1", "over2", "over3", "over4", "over5", "goal", "flag", "hlthbar", "gradient",
    "engyfont", "tallfont", "prizes", "shrapnel", "wall", "warppnt", "repel", "shield", "super",
    "Icons", "icondoor", "empburst", "rocket", "powerb", "turret", "turret2",
];

/// [`load_with`], with the install's sheets read and decoded `ahead`, several
/// at a time on a few threads, or each in its turn.
///
/// Reading and decoding the thirty-odd files is two thirds of this, and no
/// file's pixels depend on another's. Everything that has an order keeps it:
/// the sheets are packed, and a missing one is reported, in the turn it
/// always had, from what was read ahead. So the atlas is the same bytes either
/// way, which a test holds it to.
fn load_as(
    dir: &AssetDirs,
    level_tileset: Option<&[u8]>,
    overrides: &HashMap<String, Image>,
    ahead: bool,
) -> Result<Loaded, String> {
    // A sheet an LVZ file replaces is never read from the install.
    let wanted: Vec<&str> = STOCK
        .iter()
        .copied()
        .filter(|name| *name == "colors" || !overrides.contains_key(&name.to_ascii_lowercase()))
        .collect();
    let mut read: HashMap<&str, _> = if ahead {
        let images = crate::parallel::each(wanted.len(), |i| dir.load_graphic(wanted[i]));
        wanted.iter().copied().zip(images).collect()
    } else {
        HashMap::new()
    };
    let mut graphic = |name: &str| {
        debug_assert!(STOCK.contains(&name), "{name} is not read ahead");
        read.remove(name).unwrap_or_else(|| dir.load_graphic(name))
    };
    let mut atlas = AtlasBuilder::new(ATLAS_SIZE);
    let mut add = |img: &Image| {
        atlas
            .add(img)
            .ok_or_else(|| "texture atlas full".to_string())
    };

    let mut art = Art {
        white: add(&Image::filled(1, 1, [255; 4]).map_err(|e| e.to_string())?)?,
        ..Art::default()
    };

    let tileset = match level_tileset.map(decode_image) {
        Some(Ok(img)) => img,
        Some(Err(e)) => {
            log::warn!("map tileset unreadable ({e}); using default tiles");
            dir.load_graphic("tiles").map_err(|e| e.to_string())?
        }
        None => dir.load_graphic("tiles").map_err(|e| e.to_string())?,
    };
    art.tiles = add(&prepare_tileset(tileset))?;
    // Loaded before the sheet helper below, because black is a colour here (row 0
    // is "blank") and must not be keyed out.
    art.colors = match graphic("colors") {
        Ok(img) => add(&img)?,
        Err(e) => {
            log::warn!("{e}");
            Region::default()
        }
    };

    let mut sheet = |name: &str, required: bool| -> Result<Region, String> {
        if let Some(img) = overrides.get(&name.to_ascii_lowercase()) {
            return add(img);
        }
        match graphic(name) {
            Ok(mut img) => {
                img.key_black_transparent();
                add(&img)
            }
            Err(e) if required => Err(e.to_string()),
            Err(e) => {
                log::warn!("{e}");
                Ok(Region::default())
            }
        }
    };
    art.ships = sheet("ships", true)?;
    art.bullets = sheet("bullets", false)?;
    art.bombs = sheet("bombs", false)?;
    art.mines = sheet("mines", false)?;
    art.explode0 = sheet("explode0", false)?;
    art.explode1 = sheet("explode1", false)?;
    art.explode2 = sheet("explode2", false)?;
    art.warp = sheet("warp", false)?;
    art.exhaust = sheet("exhaust", false)?;
    art.over1 = sheet("over1", false)?;
    art.over2 = sheet("over2", false)?;
    art.over3 = sheet("over3", false)?;
    art.over4 = sheet("over4", false)?;
    art.over5 = sheet("over5", false)?;
    art.goal = sheet("goal", false)?;
    art.flag = sheet("flag", false)?;
    art.hlthbar = sheet("hlthbar", false)?;
    art.gradient = sheet("gradient", false)?;
    art.engyfont = sheet("engyfont", false)?;
    art.tallfont = sheet("tallfont", false)?;
    art.prizes = sheet("prizes", false)?;
    art.shrapnel = sheet("shrapnel", false)?;
    art.wall = sheet("wall", false)?;
    art.warppnt = sheet("warppnt", false)?;
    art.repel = sheet("repel", false)?;
    art.shield = sheet("shield", false)?;
    art.superpower = sheet("super", false)?;
    art.icons = sheet("Icons", false)?;
    art.icondoor = sheet("icondoor", false)?;
    art.empburst = sheet("empburst", false)?;
    art.rocket = sheet("rocket", false)?;
    art.powerb = sheet("powerb", false)?;
    art.turret = sheet("turret2", false)?;
    art.turret_sight = sheet("turret", false)?;
    drop(sheet);
    for (k, slot) in art.ship_sheets.iter_mut().enumerate() {
        if let Some(img) = overrides.get(&format!("ship{}", k + 1)) {
            // 40 square frames (10 by 4 in the stock layout).
            let side = ((img.width as f64 * img.height as f64 / 40.0).sqrt()) as u32;
            if side > 0 {
                *slot = Some((add(img)?, side));
            }
        }
    }

    let (size, pixels) = atlas.into_pixels();
    Ok((art, size, pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The art that ships with the game.
    fn classic() -> AssetDirs {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/classic");
        AssetDirs::from_roots(vec![dir])
    }

    /// Read ahead on several threads or each sheet in its turn, the atlas is
    /// the same bytes and every sheet is in the same place: with the stock
    /// art alone, with sheets an LVZ file replaced, and with a level's own
    /// tileset that cannot be read.
    #[test]
    fn art_read_ahead_is_the_art_read_in_turn() {
        let mut replaced = HashMap::new();
        let made_up = |w, h, c| Image::filled(w, h, [c, 200, 30, 255]).unwrap();
        replaced.insert("bombs".to_string(), made_up(48, 16, 1));
        replaced.insert("super".to_string(), made_up(9, 7, 2));
        replaced.insert("icons".to_string(), made_up(26, 24, 3));
        replaced.insert("ship3".to_string(), made_up(80, 8, 4));
        let none = HashMap::new();
        // A name, a level's own tileset, and the sheets an LVZ file replaced.
        type Case<'a> = (&'a str, Option<&'a [u8]>, &'a HashMap<String, Image>);
        let cases: [Case; 3] = [
            ("stock", None, &none),
            ("replaced", None, &replaced),
            (
                "a tileset that is no image",
                Some(b"not an image"),
                &replaced,
            ),
        ];
        for (name, tileset, overrides) in cases {
            let (art_a, size_a, pixels_a) = load_as(&classic(), tileset, overrides, true).unwrap();
            let (art_b, size_b, pixels_b) = load_as(&classic(), tileset, overrides, false).unwrap();
            assert_eq!(format!("{art_a:?}"), format!("{art_b:?}"), "{name}");
            assert_eq!(size_a, size_b, "{name}");
            assert!(pixels_a == pixels_b, "{name}: the atlas differs");
            assert!(art_a.ships.w > 0 && art_a.powerb.w > 0, "{name}");
            // What `load_with` gives is the one read ahead.
            let (art, size, pixels) = load_with(&classic(), tileset, overrides).unwrap();
            assert_eq!(format!("{art:?}"), format!("{art_a:?}"), "{name}");
            assert!(size == size_a && pixels == pixels_a, "{name}");
        }
        let (art, ..) = load_as(&classic(), None, &replaced, true).unwrap();
        assert_eq!((art.bombs.w, art.bombs.h), (48, 16));
        assert_eq!((art.icons.w, art.icons.h), (26, 24));
        assert_eq!(
            art.ship_sheets[2].map(|(r, side)| (r.w, side)),
            Some((80, 4))
        );
    }

    /// A folder with no art in it fails the same way either way: on the first
    /// sheet the game cannot do without.
    #[test]
    fn missing_art_is_refused_alike_read_ahead_or_in_turn() {
        let empty = std::env::temp_dir().join(format!("oss-art-none-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let dir = AssetDirs::from_roots(vec![empty.clone()]);
        let none = HashMap::new();
        let ahead = load_as(&dir, None, &none, true).map(|_| ()).unwrap_err();
        let in_turn = load_as(&dir, None, &none, false).map(|_| ()).unwrap_err();
        let _ = std::fs::remove_dir(&empty);
        assert_eq!(ahead, in_turn);
        assert!(ahead.contains("tiles"), "{ahead}");
    }
}
