//! Finds the cheapest course of a vehicle along roads or tracks from stop to stop.
//!
//! A vehicle can be at several places near a stop, and which one is best also depends on where
//! it goes next. So the search keeps the cheapest way to each of them, stop by stop, and only
//! decides at the last one.

use std::collections::{BinaryHeap, HashMap};

use crate::osm::Open;
use crate::shapes::LatLon;

/// Roads or tracks, cut into straight pieces that are used in one direction, and what it costs
/// one kind of vehicle to use them.
pub trait Network {
    /// Other ways to a stop are kept if they cost at most this much more than the best one:
    /// they can be better for the rest of the trip.
    const SPARE: f64;

    fn ends(&self, piece: usize) -> [LatLon; 2];

    /// What it costs to drive along a whole piece.
    fn cost(&self, piece: usize) -> f64;

    /// The pieces that a vehicle can drive on to, with the cost of the turn.
    fn after(&self, piece: usize) -> impl Iterator<Item = (usize, f64)>;

    /// The places from which a vehicle that has stopped can go on: the same one, and the one in
    /// the other direction if it can turn back there.
    fn leave(&self, place: Place) -> impl Iterator<Item = Place>;

    /// What the way from the start of a piece to a stop costs at least.
    fn ahead(&self, piece: usize, stop: LatLon) -> f64;

    /// What a way between two stops may cost. It is not plausible if it costs more.
    fn limit(&self, from: LatLon, to: LatLon) -> f64;
}

/// A place on a piece where a vehicle can stop.
#[derive(Clone, Copy)]
pub struct Place {
    pub piece: usize,
    /// The fraction of the piece before it.
    pub at: f64,
    /// What it costs to stop here, for example because it is far from the stop.
    pub cost: f64,
}

/// A stop, and the places near it.
pub type Stop<'a> = (LatLon, &'a [Place]);

/// The way of a vehicle.
pub struct Course {
    pub points: Vec<LatLon>,
    /// Metres from the start for every stop.
    pub along: Vec<f64>,
    /// The pieces that were driven from end to end after leaving a stop, in reverse order.
    pub passed: Vec<usize>,
}

/// The cheapest way that passes all stops in this order, or `None` if there is none that is
/// plausible.
pub fn find<N: Network>(network: &N, stops: &[Stop]) -> Option<Course> {
    let mut layers: Vec<Layer> = Vec::with_capacity(stops.len());
    for (index, (_, places)) in stops.iter().enumerate() {
        let layer = match layers.last() {
            Some(before) => reach(network, &before.states, stops[index - 1].0, stops[index]),
            None => Layer {
                states: Vec::from_iter(places.iter().map(|place| State {
                    place: *place,
                    cost: place.cost,
                    direct: None,
                })),
                before: HashMap::new(),
            },
        };
        if layer.states.is_empty() {
            return None;
        }
        layers.push(layer);
    }
    trace(network, &layers)
}

/// The cheapest ways to the places near a stop, from the states at the stop before it.
fn reach<N: Network>(network: &N, origins: &[State], from: LatLon, (goal, places): Stop) -> Layer {
    let goals: HashMap<usize, Place> = places.iter().map(|p| (p.piece, *p)).collect();
    let mut search = Search {
        costs: HashMap::new(),
        before: HashMap::new(),
        open: BinaryHeap::new(),
    };
    let enter = |search: &mut Search, before: Before, last: usize, cost: f64| {
        for (next, turn) in network.after(last) {
            let cost = cost + turn;
            search.improve(next, cost, before, cost + network.ahead(next, goal));
        }
    };
    let mut reached: HashMap<usize, State> = HashMap::new();
    let mut arrive = |place: Place, cost: f64, direct: Option<usize>| {
        let cost = cost + place.cost;
        let known = reached.get(&place.piece);
        if known.is_none_or(|state| cost < state.cost) {
            let state = State {
                place,
                cost,
                direct,
            };
            reached.insert(place.piece, state);
        }
        cost
    };
    let (mut cheapest, mut best) = (f64::INFINITY, f64::INFINITY);
    for (index, state) in origins.iter().enumerate() {
        cheapest = cheapest.min(state.cost);
        for Place { piece, at, cost } in network.leave(state.place) {
            let cost = state.cost + cost;
            if let Some(place) = goals.get(&piece).filter(|place| place.at >= at) {
                let cost = cost + (place.at - at) * network.cost(piece);
                best = best.min(arrive(*place, cost, Some(index)));
            }
            let cost = cost + (1.0 - at) * network.cost(piece);
            enter(&mut search, Before::Stop(index), piece, cost);
        }
    }
    let limit = cheapest + network.limit(from, goal);
    while let Some(Open(expected, piece)) = search.open.pop() {
        if expected > limit.min(best + N::SPARE) {
            break;
        }
        let cost = search.costs[&piece];
        if expected > cost + network.ahead(piece, goal) {
            continue;
        }
        if let Some(place) = goals.get(&piece) {
            best = best.min(arrive(*place, cost + place.at * network.cost(piece), None));
        }
        let cost = cost + network.cost(piece);
        enter(&mut search, Before::Piece(piece), piece, cost);
    }
    let mut states: Vec<State> = reached.into_values().collect();
    states.sort_unstable_by_key(|state| state.place.piece);
    Layer {
        states,
        before: search.before,
    }
}

/// Walk back from the cheapest state at the last stop and collect the points of the way.
fn trace<N: Network>(network: &N, layers: &[Layer]) -> Option<Course> {
    let last = layers.last()?.states.iter().enumerate();
    let mut state = last.min_by(|a, b| a.1.cost.total_cmp(&b.1.cost))?.0;
    // The points, and which of them are stops, in reverse order.
    let (mut points, mut stops) = (Vec::new(), Vec::new());
    let mut passed = Vec::new();
    for layer in layers.iter().rev() {
        let State { place, direct, .. } = layer.states[state];
        let [from, to] = network.ends(place.piece);
        stops.push(points.len());
        points.push(from.towards(to, place.at));
        let mut origin = direct;
        let mut piece = place.piece;
        while origin.is_none() {
            // The first layer has no way that leads to it.
            let Some(before) = layer.before.get(&piece) else {
                break;
            };
            points.push(network.ends(piece)[0]);
            match before {
                Before::Stop(stop) => origin = Some(*stop),
                Before::Piece(before) => {
                    piece = *before;
                    passed.push(piece);
                }
            }
        }
        state = origin.unwrap_or(0);
    }
    points.reverse();
    let mut metres = vec![0.0];
    for ends in points.windows(2) {
        metres.push(metres[metres.len() - 1] + ends[0].metres_to(ends[1]));
    }
    let end = points.len() - 1;
    let along = stops.iter().rev().map(|stop| metres[end - stop]).collect();
    Some(Course {
        points,
        along,
        passed,
    })
}

/// A place where the vehicle can be at a stop.
struct State {
    place: Place,
    cost: f64,
    /// The state at the stop before, if that is on the same piece. Otherwise `Layer::before`
    /// has the way that leads to the piece.
    direct: Option<usize>,
}

/// What leads to a piece.
#[derive(Clone, Copy)]
enum Before {
    /// A state at the stop before.
    Stop(usize),
    Piece(usize),
}

struct Layer {
    states: Vec<State>,
    before: HashMap<usize, Before>,
}

struct Search {
    /// The cost of the cheapest known way to the start of each piece.
    costs: HashMap<usize, f64>,
    before: HashMap<usize, Before>,
    open: BinaryHeap<Open>,
}

impl Search {
    fn improve(&mut self, piece: usize, cost: f64, before: Before, expected: f64) {
        if self.costs.get(&piece).is_none_or(|known| cost < *known) {
            self.costs.insert(piece, cost);
            self.before.insert(piece, before);
            self.open.push(Open(expected, piece));
        }
    }
}
