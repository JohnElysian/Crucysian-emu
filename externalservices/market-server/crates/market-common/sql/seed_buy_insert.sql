INSERT INTO seed_buy_orders (
               station_id, solar_system_id, constellation_id, region_id,
               type_id, price, quantity, initial_quantity, updated_at
             )
             SELECT
               s.station_id,
               s.solar_system_id,
               s.constellation_id,
               s.region_id,
               t.type_id,
               MAX(
                 ?8,
                 ROUND(
                   (
                     t.effective_base_price
                   ) * (
                     1.0 - (?1 / 100.0)
                     - ((((((s.station_id * 19) + (t.type_id * 29)) % 2001) - 1000) / 1000.0) * (?2 / 100.0))
                     - ((((((s.region_id * 11) + (t.type_id * 5)) % 2001) - 1000) / 1000.0) * (?3 / 100.0))
                   ),
                   2
                 )
               ),
               ?4,
               ?4,
               ?5
             FROM stations AS s
             CROSS JOIN seed_pricing_types AS t
             WHERE s.station_id >= ?6
               AND s.station_id <= ?7