//! Speaker layouts as FFmpeg names them, and the exact relabels between them.
//!
//! Encoders receive the layout FFmpeg's decoder reports, which is not always the one the container
//! header suggests (FFmpeg reads every 6-channel FLAC as `5.1(side)`). libopus accepts only the
//! Vorbis layouts, and `aformat` would reach them by remixing (it folds a `4.0` centre into the
//! fronts and a `6.1(back)` pair into the back centre). The only safe conversion is a relabel
//! between the side and back conventions for the same speakers, done with `channelmap`, which
//! copies samples; anything else keeps its channels discretely.

/// FFmpeg channel mask bits (`AV_CH_*`).
pub const FL: u64 = 1 << 0;
pub const FR: u64 = 1 << 1;
pub const FC: u64 = 1 << 2;
pub const LFE: u64 = 1 << 3;
pub const BL: u64 = 1 << 4;
pub const BR: u64 = 1 << 5;
pub const FLC: u64 = 1 << 6;
pub const FRC: u64 = 1 << 7;
pub const BC: u64 = 1 << 8;
pub const SL: u64 = 1 << 9;
pub const SR: u64 = 1 << 10;
const TC: u64 = 1 << 11;
const TFL: u64 = 1 << 12;
const TFC: u64 = 1 << 13;
const TFR: u64 = 1 << 14;
const TBL: u64 = 1 << 15;
const TBC: u64 = 1 << 16;
const TBR: u64 = 1 << 17;
const DL: u64 = 1 << 29;
const DR: u64 = 1 << 30;
const WL: u64 = 1 << 31;
const WR: u64 = 1 << 32;
const SDL: u64 = 1 << 33;
const SDR: u64 = 1 << 34;
const LFE2: u64 = 1 << 35;
const TSL: u64 = 1 << 36;
const TSR: u64 = 1 << 37;
const BFC: u64 = 1 << 38;
const BFL: u64 = 1 << 39;
const BFR: u64 = 1 << 40;

const CHANNELS: [(&str, u64); 30] = [
    ("FL", FL),
    ("FR", FR),
    ("FC", FC),
    ("LFE", LFE),
    ("BL", BL),
    ("BR", BR),
    ("FLC", FLC),
    ("FRC", FRC),
    ("BC", BC),
    ("SL", SL),
    ("SR", SR),
    ("TC", TC),
    ("TFL", TFL),
    ("TFC", TFC),
    ("TFR", TFR),
    ("TBL", TBL),
    ("TBC", TBC),
    ("TBR", TBR),
    ("DL", DL),
    ("DR", DR),
    ("WL", WL),
    ("WR", WR),
    ("SDL", SDL),
    ("SDR", SDR),
    ("LFE2", LFE2),
    ("TSL", TSL),
    ("TSR", TSR),
    ("BFC", BFC),
    ("BFL", BFL),
    ("BFR", BFR),
];

/// FFmpeg's named layouts up to eight channels (`libavutil/channel_layout.c`).
const NAMED: [(&str, u64); 29] = [
    ("mono", FC),
    ("stereo", FL | FR),
    ("downmix", DL | DR),
    ("2.1", FL | FR | LFE),
    ("3.0", FL | FR | FC),
    ("3.0(back)", FL | FR | BC),
    ("4.0", FL | FR | FC | BC),
    ("quad", FL | FR | BL | BR),
    ("quad(side)", FL | FR | SL | SR),
    ("3.1", FL | FR | FC | LFE),
    ("5.0", FL | FR | FC | BL | BR),
    ("5.0(side)", FL | FR | FC | SL | SR),
    ("4.1", FL | FR | FC | LFE | BC),
    ("5.1", FL | FR | FC | LFE | BL | BR),
    ("5.1(side)", FL | FR | FC | LFE | SL | SR),
    ("6.0", FL | FR | FC | BC | SL | SR),
    ("6.0(front)", FL | FR | FLC | FRC | SL | SR),
    ("3.1.2", FL | FR | FC | LFE | TFL | TFR),
    ("hexagonal", FL | FR | FC | BL | BR | BC),
    ("6.1", FL | FR | FC | LFE | BC | SL | SR),
    ("6.1(back)", FL | FR | FC | LFE | BL | BR | BC),
    ("6.1(front)", FL | FR | LFE | FLC | FRC | SL | SR),
    ("7.0", FL | FR | FC | BL | BR | SL | SR),
    ("7.0(front)", FL | FR | FC | FLC | FRC | SL | SR),
    ("7.1", FL | FR | FC | LFE | BL | BR | SL | SR),
    ("7.1(wide)", FL | FR | FC | LFE | BL | BR | FLC | FRC),
    ("7.1(wide-side)", FL | FR | FC | LFE | FLC | FRC | SL | SR),
    ("octagonal", FL | FR | FC | BL | BR | BC | SL | SR),
    ("cube", FL | FR | BL | BR | TFL | TFR | TBL | TBR),
];

/// The layouts libopus maps with channel mapping family 1 (Vorbis order, RFC 7845 §5.1.1.2),
/// indexed by channel count − 3. AAC writes the 4-6 channel ones as standard configurations.
pub const VORBIS: [(u64, &str); 6] = [
    (FL | FR | FC, "3.0"),
    (FL | FR | BL | BR, "quad"),
    (FL | FR | FC | BL | BR, "5.0"),
    (FL | FR | FC | LFE | BL | BR, "5.1"),
    (FL | FR | FC | LFE | BC | SL | SR, "6.1"),
    (FL | FR | FC | LFE | BL | BR | SL | SR, "7.1"),
];

/// Speaker positions of the main stream as FFmpeg's decoder reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speakers {
    /// FFmpeg knows only the channel count; encoders assume their default order.
    Unspecified,
    /// An FFmpeg channel mask with one bit per channel.
    Mask(u64),
    /// Positions this module does not model (ambisonics, custom orders, duplicated channels).
    Custom,
}

impl Speakers {
    /// From the `channel_layout` ffprobe reports for a stream of `channels` channels.
    pub fn parse(name: &str, channels: u16) -> Self {
        let name = name.trim();
        if name.is_empty() || name == "unknown" || name.ends_with(" channels") || name.ends_with(" channel") {
            return Speakers::Unspecified;
        }
        let mask = NAMED.iter().find(|(n, _)| *n == name).map(|(_, m)| *m).or_else(|| {
            name.split('+').try_fold(0u64, |acc, ch| {
                let bit = CHANNELS.iter().find(|(n, _)| *n == ch)?.1;
                (acc & bit == 0).then_some(acc | bit)
            })
        });
        match mask {
            Some(m) if m.count_ones() == u32::from(channels) => Speakers::Mask(m),
            _ => Speakers::Custom,
        }
    }

    pub fn has_lfe(self) -> Option<bool> {
        match self {
            Speakers::Mask(m) => Some(m & (LFE | LFE2) != 0),
            _ => None,
        }
    }
}

/// How a layout reaches a target layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mapping {
    /// Already the target.
    Exact,
    /// A `channelmap` filter that renames side ↔ back surrounds without touching samples.
    Filter(String),
}

/// Maps `mask` onto `target` (named `target_name`) when the two describe the same speakers.
pub fn map_to(mask: u64, target: u64, target_name: &str) -> Option<Mapping> {
    if mask == target {
        return Some(Mapping::Exact);
    }
    for ((from_l, from_r), (to_l, to_r)) in [((SL, SR), (BL, BR)), ((BL, BR), (SL, SR))] {
        let (from, to) = (from_l | from_r, to_l | to_r);
        if mask & from != from || mask & to != 0 || (mask & !from) | to != target {
            continue;
        }
        let pairs: Vec<String> = (0..64)
            .map(|i| 1u64 << i)
            .filter(|bit| mask & bit != 0)
            .map(|bit| {
                let out = match bit {
                    b if b == from_l => to_l,
                    b if b == from_r => to_r,
                    b => b,
                };
                format!("{}-{}", channel_name(bit), channel_name(out))
            })
            .collect();
        return Some(Mapping::Filter(format!("channelmap=map={}:channel_layout={target_name}", pairs.join("|"))));
    }
    None
}

fn channel_name(bit: u64) -> &'static str {
    CHANNELS.iter().find(|(_, b)| *b == bit).map_or("FC", |(n, _)| n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ffprobe_layouts() {
        assert_eq!(Speakers::parse("5.1(side)", 6), Speakers::Mask(FL | FR | FC | LFE | SL | SR));
        assert_eq!(Speakers::parse("FL+FR+LFE", 3), Speakers::Mask(FL | FR | LFE));
        assert_eq!(Speakers::parse("6 channels", 6), Speakers::Unspecified);
        assert_eq!(Speakers::parse("unknown", 4), Speakers::Unspecified);
        assert_eq!(Speakers::parse("", 3), Speakers::Unspecified);
        assert_eq!(Speakers::parse("5.1", 4), Speakers::Custom, "count mismatch");
        assert_eq!(Speakers::parse("FL+FL", 2), Speakers::Custom, "duplicated channel");
        assert_eq!(Speakers::parse("ambisonic 1", 4), Speakers::Custom);
        assert_eq!(Speakers::parse("7.1.4", 12), Speakers::Custom);
        assert_eq!(Speakers::parse("2.1", 3).has_lfe(), Some(true));
        assert_eq!(Speakers::parse("hexagonal", 6).has_lfe(), Some(false));
        assert_eq!(Speakers::Unspecified.has_lfe(), None);
    }

    #[test]
    fn only_side_back_renames_are_mappings() {
        let (five_one, name) = VORBIS[3];
        assert_eq!(map_to(five_one, five_one, name), Some(Mapping::Exact));
        assert_eq!(
            map_to(FL | FR | FC | LFE | SL | SR, five_one, name),
            Some(Mapping::Filter("channelmap=map=FL-FL|FR-FR|FC-FC|LFE-LFE|SL-BL|SR-BR:channel_layout=5.1".into()))
        );
        let (six_one, name) = VORBIS[4];
        assert_eq!(
            map_to(FL | FR | FC | LFE | BL | BR | BC, six_one, name),
            Some(Mapping::Filter(
                "channelmap=map=FL-FL|FR-FR|FC-FC|LFE-LFE|BL-SL|BR-SR|BC-BC:channel_layout=6.1".into()
            ))
        );
        // 4.0 has a centre and a back centre: not the quad speakers.
        assert_eq!(map_to(FL | FR | FC | BC, VORBIS[1].0, VORBIS[1].1), None);
        // 7.1(wide) puts its extra pair at the front.
        assert_eq!(map_to(FL | FR | FC | LFE | BL | BR | FLC | FRC, VORBIS[5].0, VORBIS[5].1), None);
        assert_eq!(map_to(FL | FR | BC, VORBIS[0].0, VORBIS[0].1), None);
    }
}
