//! Congestion Control Algorithms (BBR, COPA) for userspace networking

use crate::error::{XdpError, Result};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Congestion control algorithm
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionAlgorithm {
    /// BBR (Bottleneck Bandwidth and Round-trip propagation time)
    Bbr,
    /// COPA (Congestion control for Operational Packet Analysis)
    Copa,
    /// CUBIC (default Linux)
    Cubic,
    /// Reno
    Reno,
}

/// BBR state machine
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BbrState {
    Startup,
    Drain,
    ProbeBW,
    ProbeRTT,
}

/// BBR congestion control state
#[derive(Debug, Clone)]
pub struct BbrStateData {
    pub state: BbrState,
    pub pacing_rate: u64,      // bytes/sec
    pub cwnd: u64,             // bytes
    pub btlbw: u64,            // bottleneck bandwidth (bytes/sec)
    pub min_rtt: Duration,     // minimum RTT
    pub round: u64,
    pub packet_count: u64,
    pub gain_cycle: [f64; 8],  // pacing gain cycle
    pub gain_index: usize,
    pub full_bw_reached: bool,
    pub full_bw_count: u64,
}

impl Default for BbrStateData {
    fn default() -> Self {
        Self {
            state: BbrState::Startup,
            pacing_rate: 0,
            cwnd: 65535, // Initial cwnd ~ 10 MSS
            btlbw: 0,
            min_rtt: Duration::from_secs(1),
            round: 0,
            packet_count: 0,
            gain_cycle: [2.0, 2.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0],
            gain_index: 0,
            full_bw_reached: false,
            full_bw_count: 0,
        }
    }
}

/// COPA congestion control state
#[derive(Debug, Clone)]
pub struct CopaState {
    pub cwnd: u64,
    pub min_rtt: Duration,
    pub target_rate: u64,
    pub window_start: Instant,
    pub window_packets: u64,
    pub window_bytes: u64,
    pub rtt_samples: VecDeque<Duration>,
    pub delta: f64, // target delay
}

impl Default for CopaState {
    fn default() -> Self {
        Self {
            cwnd: 65535,
            min_rtt: Duration::from_secs(1),
            target_rate: 0,
            window_start: Instant::now(),
            window_packets: 0,
            window_bytes: 0,
            rtt_samples: VecDeque::with_capacity(100),
            delta: 0.05, // 5% delay target
        }
    }
}

/// Congestion control manager
pub struct CongestionControl {
    algorithm: CongestionAlgorithm,
    bbr: Mutex<BbrStateData>,
    copa: Mutex<CopaState>,
    rtt_samples: Mutex<VecDeque<Duration>>,
    last_ack: Mutex<Option<Instant>>,
    bytes_in_flight: Mutex<u64>,
}

impl CongestionControl {
    /// Create a new congestion control instance
    pub fn new(algorithm: CongestionAlgorithm) -> Self {
        Self {
            algorithm,
            bbr: Mutex::new(BbrStateData::default()),
            copa: Mutex::new(CopaState::default()),
            rtt_samples: Mutex::new(VecDeque::with_capacity(100)),
            last_ack: Mutex::new(None),
            bytes_in_flight: Mutex::new(0),
        }
    }
    
    /// Get current algorithm
    pub fn algorithm(&self) -> CongestionAlgorithm {
        self.algorithm
    }
    
    /// Set algorithm
    pub fn set_algorithm(&mut self, algorithm: CongestionAlgorithm) {
        self.algorithm = algorithm;
    }
    
    /// Record packet sent
    pub fn on_packet_sent(&self, bytes: u64, now: Instant) {
        *self.bytes_in_flight.lock() += bytes;
        
        match self.algorithm {
            CongestionAlgorithm::Bbr => self.bbr_on_packet_sent(bytes, now),
            CongestionAlgorithm::Copa => self.copa_on_packet_sent(bytes, now),
            _ => {}
        }
    }
    
    /// Record ACK received
    pub fn on_ack_received(&self, bytes: u64, rtt: Duration, now: Instant) {
        let bytes_in_flight = *self.bytes_in_flight.lock();
        *self.bytes_in_flight.lock() = bytes_in_flight.saturating_sub(bytes);
        
        // Record RTT sample
        self.rtt_samples.lock().push_back(rtt);
        if self.rtt_samples.lock().len() > 100 {
            self.rtt_samples.lock().pop_front();
        }
        
        *self.last_ack.lock() = Some(now);
        
        match self.algorithm {
            CongestionAlgorithm::Bbr => self.bbr_on_ack(bytes, rtt, now),
            CongestionAlgorithm::Copa => self.copa_on_ack(bytes, rtt, now),
            _ => {}
        }
    }
    
    /// Record packet loss
    pub fn on_loss(&self) {
        match self.algorithm {
            CongestionAlgorithm::Bbr => self.bbr_on_loss(),
            CongestionAlgorithm::Copa => self.copa_on_loss(),
            _ => {}
        }
    }
    
    /// Get current congestion window
    pub fn cwnd(&self) -> u64 {
        match self.algorithm {
            CongestionAlgorithm::Bbr => self.bbr.lock().cwnd,
            CongestionAlgorithm::Copa => self.copa.lock().cwnd,
            _ => 65535,
        }
    }
    
    /// Get current pacing rate (bytes/sec)
    pub fn pacing_rate(&self) -> u64 {
        match self.algorithm {
            CongestionAlgorithm::Bbr => self.bbr.lock().pacing_rate,
            CongestionAlgorithm::Copa => self.copa.lock().target_rate,
            _ => 0,
        }
    }
    
    /// Get minimum RTT
    pub fn min_rtt(&self) -> Duration {
        match self.algorithm {
            CongestionAlgorithm::Bbr => self.bbr.lock().min_rtt,
            CongestionAlgorithm::Copa => self.copa.lock().min_rtt,
            _ => Duration::from_secs(1),
        }
    }
    
    // BBR Implementation
    
    fn bbr_on_packet_sent(&self, bytes: u64, now: Instant) {
        let mut bbr = self.bbr.lock();
        bbr.packet_count += 1;
        bbr.cwnd = bbr.cwnd.min(bbr.pacing_rate * bbr.min_rtt.as_micros() as u64 / 1_000_000);
    }
    
    fn bbr_on_ack(&self, bytes: u64, rtt: Duration, now: Instant) {
        let mut bbr = self.bbr.lock();
        
        // Update min RTT
        if rtt < bbr.min_rtt {
            bbr.min_rtt = rtt;
        }
        
        // Update BTLBW (bottleneck bandwidth)
        let delivery_rate = bytes * 1_000_000 / rtt.as_micros().max(1) as u64;
        if delivery_rate > bbr.btlbw {
            bbr.btlbw = delivery_rate;
            bbr.full_bw_reached = true;
            bbr.full_bw_count = 0;
        } else if bbr.full_bw_reached {
            bbr.full_bw_count += 1;
        }
        
        // State machine
        match bbr.state {
            BbrState::Startup => {
                bbr.pacing_rate = (bbr.btlbw as f64 * bbr.gain_cycle[bbr.gain_index]) as u64;
                bbr.cwnd = (bbr.pacing_rate as f64 * bbr.min_rtt.as_secs_f64()) as u64;
                
                if bbr.full_bw_count >= 3 {
                    bbr.state = BbrState::Drain;
                    bbr.gain_index = 2; // Drain gain
                }
            }
            BbrState::Drain => {
                bbr.pacing_rate = bbr.btlbw;
                if bbr.cwnd <= (bbr.btlbw * bbr.min_rtt.as_micros() as u64 / 1_000_000) {
                    bbr.state = BbrState::ProbeBW;
                    bbr.gain_index = 0;
                }
            }
            BbrState::ProbeBW => {
                bbr.pacing_rate = (bbr.btlbw as f64 * bbr.gain_cycle[bbr.gain_index]) as u64;
                bbr.gain_index = (bbr.gain_index + 1) % bbr.gain_cycle.len();
            }
            BbrState::ProbeRTT => {
                bbr.pacing_rate = bbr.btlbw;
                bbr.cwnd = 4 * 1500; // 4 MSS
                // Stay in ProbeRTT for min_rtt duration
            }
        }
    }
    
    fn bbr_on_loss(&self) {
        let mut bbr = self.bbr.lock();
        if bbr.state == BbrState::Startup || bbr.state == BbrState::ProbeBW {
            // Enter ProbeRTT on loss
            bbr.state = BbrState::ProbeRTT;
        }
    }
    
    // COPA Implementation
    
    fn copa_on_packet_sent(&self, bytes: u64, now: Instant) {
        let mut copa = self.copa.lock();
        copa.window_packets += 1;
        copa.window_bytes += bytes;
    }
    
    fn copa_on_ack(&self, bytes: u64, rtt: Duration, _now: Instant) {
        let mut copa = self.copa.lock();
        
        // Update min RTT
        if rtt < copa.min_rtt {
            copa.min_rtt = rtt;
        }
        
        copa.rtt_samples.push_back(rtt);
        if copa.rtt_samples.len() > 100 {
            copa.rtt_samples.pop_front();
        }
        
        // Calculate target rate based on delay gradient
        let avg_rtt = copa.rtt_samples.iter().sum::<Duration>() / copa.rtt_samples.len() as u32;
        let delay_gradient = (avg_rtt.as_micros() as f64 - copa.min_rtt.as_micros() as f64) / copa.min_rtt.as_micros() as f64;
        
        if delay_gradient > copa.delta {
            // Reduce rate
            copa.target_rate = (copa.target_rate as f64 * 0.9) as u64;
        } else if delay_gradient < -copa.delta {
            // Increase rate
            copa.target_rate = (copa.target_rate as f64 * 1.05) as u64;
        }
        
        // Update cwnd based on target rate
        copa.cwnd = (copa.target_rate as f64 * copa.min_rtt.as_secs_f64()) as u64;
        copa.cwnd = copa.cwnd.max(4 * 1500); // Min 4 MSS
    }
    
    fn copa_on_loss(&self) {
        let mut copa = self.copa.lock();
        copa.target_rate = (copa.target_rate as f64 * 0.5) as u64;
        copa.cwnd = copa.cwnd / 2;
        copa.cwnd = copa.cwnd.max(4 * 1500);
    }
    
    /// Get BBR state
    pub fn bbr_state(&self) -> BbrState {
        self.bbr.lock().state
    }
    
    /// Get COPA state
    pub fn copa_state(&self) -> CopaState {
        self.copa.lock().clone()
    }
    
    /// Reset congestion control
    pub fn reset(&self) {
        *self.bbr.lock() = BbrStateData::default();
        *self.copa.lock() = CopaState::default();
        self.rtt_samples.lock().clear();
        *self.last_ack.lock() = None;
        *self.bytes_in_flight.lock() = 0;
    }
    
    /// Get statistics
    pub fn stats(&self) -> CongestionStats {
        CongestionStats {
            algorithm: self.algorithm,
            cwnd: self.cwnd(),
            pacing_rate: self.pacing_rate(),
            min_rtt: self.min_rtt(),
            bytes_in_flight: *self.bytes_in_flight.lock(),
            bbr_state: self.bbr_state(),
        }
    }
}

/// Congestion control statistics
#[derive(Debug, Clone)]
pub struct CongestionStats {
    pub algorithm: CongestionAlgorithm,
    pub cwnd: u64,
    pub pacing_rate: u64,
    pub min_rtt: Duration,
    pub bytes_in_flight: u64,
    pub bbr_state: BbrState,
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_bbr_default() {
        let bbr = BbrStateData::default();
        assert_eq!(bbr.state, BbrState::Startup);
        assert_eq!(bbr.cwnd, 65535);
    }
    
    #[test]
    fn test_copa_default() {
        let copa = CopaState::default();
        assert_eq!(copa.cwnd, 65535);
        assert_eq!(copa.delta, 0.05);
    }
    
    #[test]
    fn test_congestion_control() {
        let cc = CongestionControl::new(CongestionAlgorithm::Bbr);
        assert_eq!(cc.cwnd(), 65535);
        assert_eq!(cc.algorithm(), CongestionAlgorithm::Bbr);
    }
}