#[derive(Clone, PartialEq, Eq, Debug)]
enum Codec {
    Dts,
    DtsHd,
    Other(String),
}

impl Codec {
    fn name(&self) -> &str {
        match self {
            Self::Dts => "dts",
            Self::DtsHd => "dts-hd",
            Self::Other(name) => name,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AudioPassthrough(Vec<Codec>);

impl AudioPassthrough {
    #[must_use]
    pub fn parse(list: &str) -> Self {
        let mut codecs: Vec<Codec> = list
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| match name {
                "dts" => Codec::Dts,
                "dts-hd" => Codec::DtsHd,
                other => Codec::Other(other.to_owned()),
            })
            .collect();
        if codecs.contains(&Codec::DtsHd) {
            codecs.retain(|codec| *codec != Codec::Dts);
        }
        Self(codecs)
    }

    #[must_use]
    pub fn audio_spdif(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        Some(self.0.iter().map(Codec::name).collect::<Vec<_>>().join(","))
    }
}
