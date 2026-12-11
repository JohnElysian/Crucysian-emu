INSERT INTO region_summaries (
           region_id, type_id, best_ask_price, total_ask_quantity, best_ask_station_id,
           best_bid_price, total_bid_quantity, best_bid_station_id, updated_at
         )
         WITH sell_agg AS (
           SELECT
             region_id,
             type_id,
             MIN(price) AS best_ask_price,
             SUM(quantity_value) AS total_ask_quantity
           FROM (
             SELECT region_id, type_id, price, quantity AS quantity_value
             FROM seed_stock
             WHERE quantity > 0
             UNION ALL
             SELECT region_id, type_id, price, vol_remaining AS quantity_value
             FROM market_orders
             WHERE state = 'open' AND bid = 0 AND vol_remaining > 0
           )
           GROUP BY region_id, type_id
         ),
         sell_station AS (
           SELECT s.region_id, s.type_id, MIN(s.station_id) AS station_id
           FROM (
             SELECT region_id, type_id, station_id, price
             FROM seed_stock
             WHERE quantity > 0
             UNION ALL
             SELECT region_id, type_id, station_id, price
             FROM market_orders
             WHERE state = 'open' AND bid = 0 AND vol_remaining > 0
           ) AS s
           JOIN sell_agg
             ON sell_agg.region_id = s.region_id
            AND sell_agg.type_id = s.type_id
            AND sell_agg.best_ask_price = s.price
           GROUP BY s.region_id, s.type_id
         ),
         buy_agg AS (
           SELECT
             region_id,
             type_id,
             MAX(price) AS best_bid_price,
             SUM(quantity_value) AS total_bid_quantity
           FROM (
             SELECT region_id, type_id, price, quantity AS quantity_value
             FROM seed_buy_orders
             WHERE quantity > 0
             UNION ALL
             SELECT region_id, type_id, price, vol_remaining AS quantity_value
             FROM market_orders
             WHERE state = 'open' AND bid = 1 AND source = 'player' AND vol_remaining > 0
           )
           GROUP BY region_id, type_id
         ),
         buy_station AS (
           SELECT b.region_id, b.type_id, MIN(b.station_id) AS station_id
           FROM (
             SELECT region_id, type_id, station_id, price
             FROM seed_buy_orders
             WHERE quantity > 0
             UNION ALL
             SELECT region_id, type_id, station_id, price
             FROM market_orders
             WHERE state = 'open' AND bid = 1 AND source = 'player' AND vol_remaining > 0
           ) AS b
           JOIN buy_agg
             ON buy_agg.region_id = b.region_id
            AND buy_agg.type_id = b.type_id
            AND buy_agg.best_bid_price = b.price
           GROUP BY b.region_id, b.type_id
         )
         SELECT
           COALESCE(sell_agg.region_id, buy_agg.region_id) AS region_id,
           COALESCE(sell_agg.type_id, buy_agg.type_id) AS type_id,
           sell_agg.best_ask_price,
           COALESCE(sell_agg.total_ask_quantity, 0),
           sell_station.station_id,
           buy_agg.best_bid_price,
           COALESCE(buy_agg.total_bid_quantity, 0),
           buy_station.station_id,
           ?1
         FROM sell_agg
         LEFT JOIN sell_station
           ON sell_station.region_id = sell_agg.region_id
          AND sell_station.type_id = sell_agg.type_id
         LEFT JOIN buy_agg
           ON buy_agg.region_id = sell_agg.region_id
          AND buy_agg.type_id = sell_agg.type_id
         LEFT JOIN buy_station
           ON buy_station.region_id = COALESCE(sell_agg.region_id, buy_agg.region_id)
          AND buy_station.type_id = COALESCE(sell_agg.type_id, buy_agg.type_id)
         UNION
         SELECT
           buy_agg.region_id,
           buy_agg.type_id,
           NULL,
           0,
           NULL,
           buy_agg.best_bid_price,
           COALESCE(buy_agg.total_bid_quantity, 0),
           buy_station.station_id,
           ?1
         FROM buy_agg
         LEFT JOIN buy_station
           ON buy_station.region_id = buy_agg.region_id
          AND buy_station.type_id = buy_agg.type_id
         WHERE NOT EXISTS (
           SELECT 1
           FROM sell_agg
           WHERE sell_agg.region_id = buy_agg.region_id
             AND sell_agg.type_id = buy_agg.type_id
         )