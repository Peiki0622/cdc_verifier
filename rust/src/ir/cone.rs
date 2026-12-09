//! Bounded backward combinational cone walker with reusable O(1)-reset visit tracker.

use crate::ir::netlist::{BitDriver, BitId, CellId, Netlist};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy)]
pub struct ConeLimits {
    pub max_depth: usize,
    pub max_visited_bits: usize,
}

impl Default for ConeLimits {
    fn default() -> Self {
        Self {
            max_depth: 512,
            max_visited_bits: 100_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConeEndpoint {
    pub bit: BitId,
    pub depth: usize,
    pub kind: EndpointKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    TopInputPort { port_idx: u32, bit_pos: u32 },
    SequentialCell { cell_id: CellId },
    BlackboxCell { cell_id: CellId },
    Undriven,
}

#[derive(Debug, Clone)]
pub struct ConeTrace {
    pub endpoints: Vec<ConeEndpoint>,
    pub comb_cells_visited: usize,
    pub truncated: bool,
}

/// Zero-allocation generation-stamped visit tracker for repeated graph traversals.
pub struct VisitTracker {
    stamps: Vec<u32>,
    gen: u32,
}

impl VisitTracker {
    pub fn new(num_bits: usize) -> Self {
        Self {
            stamps: vec![0; num_bits],
            gen: 0,
        }
    }

    #[inline]
    pub fn reset(&mut self) {
        self.gen = self.gen.wrapping_add(1);
        if self.gen == 0 {
            self.stamps.fill(0);
            self.gen = 1;
        }
    }

    #[inline]
    pub fn mark(&mut self, bit: BitId) -> bool {
        let idx = bit.index();
        if idx >= self.stamps.len() {
            return false;
        }
        if self.stamps[idx] == self.gen {
            false
        } else {
            self.stamps[idx] = self.gen;
            true
        }
    }
}

/// Walk backwards from `start_bit` using a fresh `VisitTracker`.
pub fn trace_backward_cone(nl: &Netlist, start_bit: BitId, limits: ConeLimits) -> ConeTrace {
    let mut tracker = VisitTracker::new(nl.num_bits);
    trace_backward_cone_with_tracker(nl, start_bit, limits, &mut tracker)
}

/// Walk backwards from `start_bit` reusing `tracker` (O(1) reset, zero heap allocation for stamps).
pub fn trace_backward_cone_with_tracker(
    nl: &Netlist,
    start_bit: BitId,
    limits: ConeLimits,
    tracker: &mut VisitTracker,
) -> ConeTrace {
    tracker.reset();
    let mut queue = VecDeque::new();
    let mut endpoints = Vec::new();
    let mut comb_cells_visited = 0usize;
    let mut truncated = false;

    if !start_bit.is_const() && tracker.mark(start_bit) {
        queue.push_back((start_bit, 0usize));
    }

    let mut visited_count = 1usize;

    while let Some((bit, depth)) = queue.pop_front() {
        let Some(driver) = nl.driver_of(bit) else {
            endpoints.push(ConeEndpoint {
                bit,
                depth,
                kind: EndpointKind::Undriven,
            });
            continue;
        };

        match driver {
            BitDriver::Port { port_idx, bit_pos } => {
                endpoints.push(ConeEndpoint {
                    bit,
                    depth,
                    kind: EndpointKind::TopInputPort { port_idx, bit_pos },
                });
            }
            BitDriver::CellOut { cell_id, .. } => {
                let cell = nl.cell(cell_id);
                if cell.kind.is_sequential() {
                    endpoints.push(ConeEndpoint {
                        bit,
                        depth,
                        kind: EndpointKind::SequentialCell { cell_id },
                    });
                } else if !cell.kind.is_combinational() {
                    endpoints.push(ConeEndpoint {
                        bit,
                        depth,
                        kind: EndpointKind::BlackboxCell { cell_id },
                    });
                } else {
                    if depth >= limits.max_depth {
                        truncated = true;
                        continue;
                    }
                    comb_cells_visited += 1;
                    for (_, in_bits) in &cell.inputs {
                        for &in_bit in in_bits {
                            if in_bit.is_const() {
                                continue;
                            }
                            if tracker.mark(in_bit) {
                                if visited_count >= limits.max_visited_bits {
                                    truncated = true;
                                    break;
                                }
                                visited_count += 1;
                                queue.push_back((in_bit, depth + 1));
                            }
                        }
                    }
                }
            }
        }
    }

    ConeTrace {
        endpoints,
        comb_cells_visited,
        truncated,
    }
}
