//! Transport settings shared by the node, provisioning and the client.
//! The control plane only needs the serialized form.
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

/// Outbound packet queue on each sender.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Queue {
    /// Existing throughput-oriented buffers.
    #[default]
    Throughput,
    /// Shorter write-ahead buffers.
    Responsive,
    /// Round-robin inner flows.
    Fair,
    /// Fair scheduling and feedback-based pacing.
    Adaptive,
}

/// QUIC congestion controller. TCP keeps the OS controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuicCc {
    /// Quinn's default.
    #[default]
    Cubic,
    /// Experimental BBR.
    Bbr,
}

/// Per-carrier performance hints. The node enforces subscription limits independently.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tuning {
    /// Queue policy for both directions.
    pub queue: Queue,
    /// QUIC controller for both directions.
    pub quic_cc: QuicCc,
    /// Client send target, or ceiling with adaptive pacing, in Mbit/s.
    pub upload_mbps: Option<NonZeroU32>,
    /// Server send target, or ceiling with adaptive pacing, in Mbit/s.
    pub download_mbps: Option<NonZeroU32>,
}

impl Tuning {
    /// Preserve the existing v2 document when the operator uses defaults.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Client-side engine settings.
    #[cfg(feature = "foldfin")]
    pub fn client(self) -> ::foldfin::transport::TransportConfig {
        self.engine(self.upload_mbps)
    }

    /// Node-side engine settings.
    #[cfg(feature = "foldfin")]
    pub fn server(self) -> ::foldfin::transport::TransportConfig {
        self.engine(self.download_mbps)
    }

    #[cfg(feature = "foldfin")]
    fn engine(self, rate: Option<NonZeroU32>) -> ::foldfin::transport::TransportConfig {
        use ::foldfin::transport::{Congestion, QueuePolicy, TransportConfig};
        TransportConfig {
            queue: match self.queue {
                Queue::Throughput => QueuePolicy::Throughput,
                Queue::Responsive => QueuePolicy::Responsive,
                Queue::Fair => QueuePolicy::Fair,
                Queue::Adaptive => QueuePolicy::Adaptive,
            },
            congestion: match self.quic_cc {
                QuicCc::Cubic => Congestion::Cubic,
                QuicCc::Bbr => Congestion::Bbr,
            },
            vpn_rate_mbps: rate,
            on_sample: None,
        }
    }
}

#[cfg(all(test, feature = "foldfin"))]
mod tests {
    use super::*;
    #[test]
    fn tuning_is_strict_and_directional() {
        let tuning: Tuning =
            toml::from_str("queue='adaptive'\nquic_cc='bbr'\nupload_mbps=5\ndownload_mbps=20")
                .unwrap();
        assert_eq!(tuning.client().vpn_rate_mbps, NonZeroU32::new(5));
        assert_eq!(tuning.server().vpn_rate_mbps, NonZeroU32::new(20));
        assert_eq!(
            tuning.client().queue,
            ::foldfin::transport::QueuePolicy::Adaptive
        );
        assert_eq!(
            tuning.server().congestion,
            ::foldfin::transport::Congestion::Bbr
        );
        assert!(toml::from_str::<Tuning>("queue='unknown'").is_err());
        assert!(toml::from_str::<Tuning>("upload_mbps=0").is_err());
        assert!(toml::from_str::<Tuning>("downlod_mbps=20").is_err());
    }
}
