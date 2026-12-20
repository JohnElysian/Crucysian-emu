INSERT INTO region_summaries (
  region_id, type_id, best_ask_price, total_ask_quantity, best_ask_station_id,
  best_bid_price, total_bid_quantity, best_bid_station_id, updated_at
)
WITH a AS (SELECT min(price) AS best, sum(qty) AS qty FROM (
    SELECT price, quantity AS qty FROM seed_stock
      WHERE region_id=?2 AND type_id=?3 AND quantity>0
    UNION ALL
    SELECT price, vol_remaining AS qty FROM market_orders
      WHERE region_id=?2 AND type_id=?3 AND bid=0 AND state='open' AND vol_remaining>0
)), b AS (SELECT max(price) AS best, sum(qty) AS qty FROM (
    SELECT price, quantity AS qty FROM seed_buy_orders
      WHERE region_id=?2 AND type_id=?3 AND quantity>0
    UNION ALL
    SELECT price, vol_remaining AS qty FROM market_orders
      WHERE region_id=?2 AND type_id=?3 AND bid=1 AND state='open' AND vol_remaining>0 AND source='player'
))
SELECT ?2, ?3, a.best, coalesce(a.qty,0),
  (SELECT min(station_id) FROM (
    SELECT min(station_id) AS station_id FROM seed_stock
      WHERE region_id=?2 AND type_id=?3 AND quantity>0 AND price=a.best
    UNION ALL
    SELECT min(station_id) AS station_id FROM market_orders
      WHERE region_id=?2 AND type_id=?3 AND bid=0 AND state='open' AND vol_remaining>0 AND price=a.best
  )),
  b.best, coalesce(b.qty,0),
  (SELECT min(station_id) FROM (
    SELECT min(station_id) AS station_id FROM seed_buy_orders
      WHERE region_id=?2 AND type_id=?3 AND quantity>0 AND price=b.best
    UNION ALL
    SELECT min(station_id) AS station_id FROM market_orders
      WHERE region_id=?2 AND type_id=?3 AND bid=1 AND state='open' AND vol_remaining>0 AND source='player' AND price=b.best
  )), ?1
FROM a CROSS JOIN b WHERE a.qty IS NOT NULL OR b.qty IS NOT NULL
ON CONFLICT(region_id,type_id) DO UPDATE SET
  best_ask_price=excluded.best_ask_price, total_ask_quantity=excluded.total_ask_quantity,
  best_ask_station_id=excluded.best_ask_station_id, best_bid_price=excluded.best_bid_price,
  total_bid_quantity=excluded.total_bid_quantity, best_bid_station_id=excluded.best_bid_station_id,
  updated_at=excluded.updated_at
