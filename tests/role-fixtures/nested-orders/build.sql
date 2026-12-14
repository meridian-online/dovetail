-- Deterministic nested orders fixture: what an explorer would have loaded from
-- a shop's order export, one nested column per kind of nesting. No random(),
-- no file reads; rows come from range() and hash() arithmetic.
-- The answer's tables are built from these by answer.sql; answer-key.json
-- says what each is and where it is unpicked from.

-- A stable pseudo-random number, as a signed integer so it can index a list.
CREATE TEMP MACRO h(x) AS CAST(hash(x) % 1000000007 AS BIGINT);

CREATE TABLE customers AS SELECT
    'C' || lpad(CAST(i AS VARCHAR), 4, '0') AS customer_id,
    'Customer ' || CAST(i AS VARCHAR) AS name,
    'customer' || CAST(i AS VARCHAR) || '@example.com' AS email
FROM range(1, 41) t(i);

CREATE TABLE products AS SELECT
    'P' || lpad(CAST(i AS VARCHAR), 3, '0') AS sku,
    'Product ' || CAST(i AS VARCHAR) AS title,
    CAST(round(2 + (i % 17) * 1.25, 2) AS DECIMAL(9,2)) AS price
FROM range(1, 26) t(i);

-- line_items: 1 to 5 per order, each sku a product.
-- tags: 0 to 3 free words that name no table's key.
-- attributes: 0 to 3 of six keys, never repeated within an order.
-- billing_contacts: always exactly one element.
-- related_skus: 0 to 3 distinct products.
-- note: a struct whose text field is "#text", as an XML element lands.
CREATE TABLE orders AS
WITH base AS (
    SELECT
        i,
        1 + h(i * 3) % 5 AS n_items,
        CAST(h(i * 5) % 4 AS BIGINT) AS n_tags,
        CAST(h(i * 7) % 4 AS BIGINT) AS n_attrs,
        CAST(h(i * 11) % 4 AS BIGINT) AS n_related,
        CAST(h(i * 13) % 6 AS BIGINT) AS attr_start,
        CAST(h(i * 17) % 25 AS BIGINT) AS related_start
    FROM range(1, 201) t(i)
)
SELECT
    CAST(i AS INTEGER) AS order_id,
    'C' || lpad(CAST(1 + h(i * 19) % 40 AS VARCHAR), 4, '0') AS customer_id,
    DATE '2024-01-01' + CAST((i * 3) % 365 AS INTEGER) AS placed_at,
    CAST(list_transform(range(n_items), lambda k: struct_pack(
        sku := 'P' || lpad(CAST(1 + h(i * 31 + k) % 25 AS VARCHAR), 3, '0'),
        qty := CAST(1 + h(i * 37 + k) % 4 AS INTEGER),
        unit_price := CAST(round(2 + (h(i * 41 + k) % 900) / 100.0, 2) AS DECIMAL(9,2))
    )) AS STRUCT(sku VARCHAR, qty INTEGER, unit_price DECIMAL(9,2))[]) AS line_items,
    struct_pack(
        street := CAST(1 + i % 90 AS VARCHAR) || ' High Street',
        city := ['Leeds', 'Bath', 'York', 'Derby', 'Exeter'][1 + i % 5],
        postcode := 'AB' || CAST(1 + i % 9 AS VARCHAR) || ' ' || CAST(1 + i % 7 AS VARCHAR) || 'CD'
    ) AS shipping_address,
    CAST(list_transform(range(n_tags), lambda k:
        ['rush', 'fragile', 'repeat', 'wholesale', 'sample', 'backorder', 'giftwrap', 'pickup'][1 + h(i * 43 + k) % 8]
    ) AS VARCHAR[]) AS tags,
    CAST(list_transform(range(n_attrs), lambda k: struct_pack(
        "key" := ['colour', 'size', 'gift', 'channel', 'promo', 'source'][1 + (attr_start + k) % 6],
        "value" := 'v' || CAST(h(i * 47 + k) % 5 AS VARCHAR)
    )) AS STRUCT("key" VARCHAR, "value" VARCHAR)[]) AS attributes,
    CAST([struct_pack("name" := 'Contact ' || CAST(i AS VARCHAR),
                      email := 'contact' || CAST(i AS VARCHAR) || '@example.com')]
         AS STRUCT("name" VARCHAR, email VARCHAR)[]) AS billing_contacts,
    CAST(list_transform(range(n_related), lambda k:
        'P' || lpad(CAST(1 + (related_start + k * 7) % 25 AS VARCHAR), 3, '0')
    ) AS VARCHAR[]) AS related_skus,
    struct_pack("#text" := 'Note for order ' || CAST(i AS VARCHAR),
                lang := ['en', 'fr', 'de'][1 + i % 3]) AS note
FROM base;
