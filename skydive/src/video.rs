use anyhow::{Result, ensure};
use openh264::{
    OpenH264API,
    encoder::{
        BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Level, Profile,
        RateControlMode, VuiConfig,
    },
    formats::{RgbaSliceU8, YUVBuffer},
};

pub struct Video {
    encoder: Encoder,
    yuv: YUVBuffer,
    size: (usize, usize),
    pub rgba: Vec<u8>,
}

impl Video {
    pub fn new(width: usize, height: usize, fps: u8) -> Result<Self> {
        ensure!(
            (16..=1280).contains(&width)
                && (16..=1280).contains(&height)
                && width.is_multiple_of(2)
                && height.is_multiple_of(2)
                && width.div_ceil(16) * height.div_ceil(16) <= 3600
                && (1..=30).contains(&fps),
            "invalid H.264 Level 3.1 dimensions or rate"
        );
        let config = EncoderConfig::new()
            .profile(Profile::Baseline)
            .level(Level::Level_3_1)
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .bitrate(BitRate::from_bps(3_000_000))
            .rate_control_mode(RateControlMode::Bufferbased)
            .skip_frames(false)
            .debug(false)
            .intra_frame_period(IntraFramePeriod::from_num_frames(u32::from(fps) * 2))
            .vui(VuiConfig::bt601());
        Ok(Self {
            encoder: Encoder::with_api_config(OpenH264API::from_source(), config)?,
            yuv: YUVBuffer::new(width, height),
            size: (width, height),
            rgba: vec![0; width * height * 4],
        })
    }

    pub fn encode(&mut self) -> Result<Vec<u8>> {
        self.yuv.read_rgba8(RgbaSliceU8::new(&self.rgba, self.size));
        let encoded = self.encoder.encode(&self.yuv)?.to_vec();
        ensure!(!encoded.is_empty(), "empty H.264 frame");
        Ok(encoded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::{decoder::Decoder, formats::YUVSource};
    #[test]
    fn roundtrip() -> Result<()> {
        assert!(Video::new(1280, 722, 12).is_err());
        assert!(Video::new(17, 16, 12).is_err());
        let mut video = Video::new(320, 180, 10)?;
        let mut decoder = Decoder::new()?;
        for brightness in [0, 255, 60] {
            video.rgba.fill(brightness);
            let annex = video.encode()?;
            let decoded = decoder.decode(&annex)?.expect("decoded frame");
            assert_eq!(decoded.dimensions(), (320, 180));
            assert!(decoded.y()[0].abs_diff(brightness) < 25);
        }
        Ok(())
    }
}
