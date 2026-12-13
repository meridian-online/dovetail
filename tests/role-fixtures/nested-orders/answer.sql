-- The answer's tables, built from the loaded ones in build.sql: the two lists
-- with identity become tables, the singletons and wrappers are neatened in
-- place, and the plain struct and tag list stay nested.

CREATE TEMP TABLE landed_customers AS SELECT * FROM customers;
CREATE TEMP TABLE landed_products AS SELECT * FROM products;
CREATE TEMP TABLE landed_orders AS SELECT * FROM orders;

CREATE OR REPLACE TABLE customers AS SELECT * FROM landed_customers;

CREATE OR REPLACE TABLE products AS SELECT * FROM landed_products;

CREATE OR REPLACE TABLE orders AS SELECT
    order_id,
    customer_id,
    placed_at,
    shipping_address,
    tags,
    struct_pack(
        colour := list_extract(list_transform(list_filter(attributes, lambda a: a."key" = 'colour'), lambda a: a."value"), 1),
        size := list_extract(list_transform(list_filter(attributes, lambda a: a."key" = 'size'), lambda a: a."value"), 1),
        gift := list_extract(list_transform(list_filter(attributes, lambda a: a."key" = 'gift'), lambda a: a."value"), 1),
        channel := list_extract(list_transform(list_filter(attributes, lambda a: a."key" = 'channel'), lambda a: a."value"), 1),
        promo := list_extract(list_transform(list_filter(attributes, lambda a: a."key" = 'promo'), lambda a: a."value"), 1),
        source := list_extract(list_transform(list_filter(attributes, lambda a: a."key" = 'source'), lambda a: a."value"), 1)
    ) AS attributes,
    billing_contacts[1] AS billing_contacts,
    note."#text" AS note
FROM landed_orders;

CREATE OR REPLACE TABLE orders_line_items AS SELECT
    order_id,
    CAST(position AS INTEGER) AS position,
    item.sku AS sku,
    item.qty AS qty,
    item.unit_price AS unit_price
FROM (
    SELECT order_id, generate_subscripts(line_items, 1) AS position, unnest(line_items) AS item
    FROM landed_orders
);

CREATE OR REPLACE TABLE orders_related_skus AS SELECT DISTINCT
    order_id,
    unnest(related_skus) AS related_sku
FROM landed_orders;
