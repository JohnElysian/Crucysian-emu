INSERT INTO seed_pricing_types (type_id, effective_base_price)
         SELECT type_id,
                CASE
                  WHEN base_price IS NOT NULL AND base_price > 0 THEN base_price
                  ELSE (?1 + ((type_id % ?2) * ?3))
                END
         FROM market_types
         ORDER BY type_id