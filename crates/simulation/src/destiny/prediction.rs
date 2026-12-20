//! Motion between updates for a single client. The movable ship is the
//! only possible solid in this park. Follow/orbit coordinates come from
//! one non-solid reference. Neither can collide with anything else, so
//! allocating a spatial tree on every warp step would have no effect.
//! The integrator, target following and warp/drop times are unchanged.
use super::{Ball, Ballpark, DestinyError, Mode, Vector};

pub struct ShipPrediction {
    park: Ballpark,
    ship: i64,
}

impl ShipPrediction {
    pub fn new(tick: i32, ball: Ball) -> Result<Self, DestinyError> {
        if !ball.is_free() || matches!(ball.mode, Mode::Missile { .. } | Mode::Rigid) {
            return Err(DestinyError::Invalid);
        }
        let ship = ball.id;
        let mut park = Ballpark::new(tick, 2);
        park.spatial = false;
        park.add(ball)?;
        Ok(Self { park, ship })
    }

    pub fn ship(&self) -> &Ball {
        &self.park.balls[&self.ship]
    }
    pub fn tick(&self) -> i32 {
        self.park.tick()
    }
    pub fn evolve(&mut self) -> i32 {
        self.park.evolve()
    }
    pub fn add_target(
        &mut self,
        id: i64,
        radius: f32,
        position: Vector,
    ) -> Result<(), DestinyError> {
        self.park.add(Ball::rigid(id, radius, position, 0))
    }
    pub fn remove_target(&mut self, id: i64) {
        if id != self.ship {
            self.park.remove(id);
        }
    }
    pub fn set_position(&mut self, id: i64, point: Vector) -> Result<(), DestinyError> {
        self.park.set_position(id, point)
    }
    pub fn set_velocity(&mut self, velocity: Vector) -> Result<(), DestinyError> {
        self.park.set_velocity(self.ship, velocity)
    }
    pub fn set_speed_fraction(&mut self, fraction: f32) -> Result<(), DestinyError> {
        self.park.set_speed_fraction(self.ship, fraction)
    }
    pub fn stop(&mut self) -> Result<(), DestinyError> {
        self.park.stop(self.ship)
    }
    pub fn goto_direction(&mut self, dir: Vector) -> Result<(), DestinyError> {
        self.park.goto_direction(self.ship, dir)
    }
    pub fn goto_point(&mut self, point: Vector) -> Result<(), DestinyError> {
        self.park.goto_point(self.ship, point)
    }
    pub fn orbit(&mut self, target: i64, range: f32) -> Result<(), DestinyError> {
        self.park.orbit(self.ship, target, range)
    }
    pub fn follow(&mut self, target: i64, range: f32) -> Result<(), DestinyError> {
        self.park.follow(self.ship, target, range)
    }
    pub fn warp_to(&mut self, point: Vector, range: f64, factor: i64) -> Result<(), DestinyError> {
        self.park.warp_to(self.ship, point, range, factor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::destiny::{AU, FLAG_MASSIVE};

    #[test]
    fn one_ship_and_a_waypoint_match_full_motion_at_every_tick() {
        let ship = Ball::free(
            1,
            40.,
            1_200_000.,
            330.,
            3.2,
            [0.; 3],
            [0.; 3],
            FLAG_MASSIVE,
        );
        let mut full = Ballpark::new(0, 2);
        full.add(ship.clone()).unwrap();
        let mut predicted = ShipPrediction::new(0, ship).unwrap();
        let point = [2_100., 700., 0.];
        full.add(Ball::rigid(2, 100., point, 0)).unwrap();
        predicted.add_target(2, 100., point).unwrap();
        // The server sends SetSpeedFraction before a stopped ship moves.
        full.set_speed_fraction(1, 1.).unwrap();
        predicted.set_speed_fraction(1.).unwrap();
        full.follow(1, 2, 100.).unwrap();
        predicted.follow(2, 100.).unwrap();
        let mut entered_warp = false;
        for n in 0..600 {
            if n == 50 {
                full.orbit(1, 2, 700.).unwrap();
                predicted.orbit(2, 700.).unwrap();
            }
            if n == 150 {
                full.remove(2);
                predicted.remove_target(2);
                let goal = [0., 0., 10. * AU];
                full.warp_to(1, goal, 15_000., 30).unwrap();
                predicted.warp_to(goal, 15_000., 30).unwrap();
            }
            assert_eq!(full.evolve(), predicted.evolve());
            assert_eq!(full.ball(1).unwrap(), predicted.ship(), "tick {n}");
            entered_warp |= full.in_warp(1);
        }
        assert!(entered_warp);
        assert_eq!(predicted.ship().mode, Mode::Stop);
        assert!(predicted.park.bubble_of(1).is_none());
    }
}
