INSERT INTO system_seed_summaries (
           solar_system_id, type_id, best_ask_price, total_ask_quantity, best_ask_station_id,
           best_bid_price, total_bid_quantity, best_bid_station_id, updated_at
         )
         WITH sell_agg AS (
           SELECT solar_system_id, type_id, MIN(price) AS best_ask_price,
                  SUM(quantity) AS total_ask_quantity
           FROM seed_stock
           WHERE region_id = ?1 AND quantity > 0
           GROUP BY solar_system_id, type_id
         ), sell_station AS (
           SELECT seed.solar_system_id, seed.type_id, MIN(seed.station_id) AS station_id
           FROM seed_stock AS seed
           JOIN sell_agg
             ON sell_agg.solar_system_id = seed.solar_system_id
            AND sell_agg.type_id = seed.type_id
            AND sell_agg.best_ask_price = seed.price
           WHERE seed.region_id = ?1 AND seed.quantity > 0
           GROUP BY seed.solar_system_id, seed.type_id
         ), buy_agg AS (
           SELECT solar_system_id, type_id, MAX(price) AS best_bid_price,
                  SUM(quantity) AS total_bid_quantity
           FROM seed_buy_orders
           WHERE region_id = ?1 AND quantity > 0
           GROUP BY solar_system_id, type_id
         ), buy_station AS (
           SELECT seed.solar_system_id, seed.type_id, MIN(seed.station_id) AS station_id
           FROM seed_buy_orders AS seed
           JOIN buy_agg
             ON buy_agg.solar_system_id = seed.solar_system_id
            AND buy_agg.type_id = seed.type_id
            AND buy_agg.best_bid_price = seed.price
           WHERE seed.region_id = ?1 AND seed.quantity > 0
           GROUP BY seed.solar_system_id, seed.type_id
         ), keys AS (
           SELECT solar_system_id, type_id FROM sell_agg
           UNION
           SELECT solar_system_id, type_id FROM buy_agg
         )
         SELECT keys.solar_system_id, keys.type_id,
                sell_agg.best_ask_price, COALESCE(sell_agg.total_ask_quantity, 0),
                sell_station.station_id,
                buy_agg.best_bid_price, COALESCE(buy_agg.total_bid_quantity, 0),
                buy_station.station_id, ?2
         FROM keys
         LEFT JOIN sell_agg
           ON sell_agg.solar_system_id = keys.solar_system_id
          AND sell_agg.type_id = keys.type_id
         LEFT JOIN sell_station
           ON sell_station.solar_system_id = keys.solar_system_id
          AND sell_station.type_id = keys.type_id
         LEFT JOIN buy_agg
           ON buy_agg.solar_system_id = keys.solar_system_id
          AND buy_agg.type_id = keys.type_id
         LEFT JOIN buy_station
           ON buy_station.solar_system_id = keys.solar_system_id
          AND buy_station.type_id = keys.type_id