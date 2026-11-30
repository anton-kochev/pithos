/// `Headless` is the sandboxed Chromium sidecar. `Host` is a dedicated Chrome
/// on the Mac that Pithos launches and gates; it needs no Chromium image.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BrowserMode {
    #[default]
    Headless,
    Host,
}

impl BrowserMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Headless => "headless",
            Self::Host => "host",
        }
    }

    /// Only headless runs build and start the Chromium sidecar image.
    pub const fn uses_sidecar_image(self) -> bool {
        matches!(self, Self::Headless)
    }
}

/// Invocation-scoped runtime selection, independent of project configuration.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BrowserSelection {
    #[default]
    Disabled,
    Enabled(BrowserMode),
}

impl BrowserSelection {
    pub const fn mode(self) -> Option<BrowserMode> {
        match self {
            Self::Disabled => None,
            Self::Enabled(mode) => Some(mode),
        }
    }

    pub const fn client_layer(self) -> BrowserClientLayer {
        match self {
            Self::Disabled => BrowserClientLayer::Absent,
            Self::Enabled(_) => BrowserClientLayer::Included,
        }
    }
}

/// Image construction never depends on the runtime display mode.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BrowserClientLayer {
    #[default]
    Absent,
    Included,
}
