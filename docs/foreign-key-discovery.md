# Statistical foreign-key and join discovery

This document is a research baseline and scoring proposal for statistical foreign-key discovery in Dovetail. None of the proposed scoring changes below are implemented yet in `crates/dovetail-core/src/relate.rs`, `evidence.rs`, or `identifiers.rs`; they record the evidence and staged plan ahead of implementation.

**Recommendation:** Replace `EXCLUDED_KEY_LABELS`, narrow spelling-only key credit, and the row-only 5% `ORPHAN_TOLERANCE` cut-off with a grounded statistical scoring model built on four auditable signals: **skew-invariant distinct containment**, **rank-normalised 1D Quantile Earth Mover's Distance (EMD)**, **token-aware lexical plus two-tier semantic agreement**, and **HoPF-style holistic primary-key scoring and disambiguation**. Keep `Accepted` strictly orphan-free against unique parents (`orphan_count == 0` and `parent_unique == true`), and surface dirty natural-key joins as `Suggested` with explicit row-level and distinct-value unmatched counts.

Benchmarked across all 25 databases of the CTU Prague Relational Dataset Repository (321 tables, 359 non-empty cross-table single-column declared foreign keys, 20,363 measured pairs), a 4-table real-world geography workspace (`world_cities`, `countries`, `airports`, `us_states`), Dovetail's three regression fixtures, and a 10-case adversarial trap suite, the proposed model (**M2**) lifts:

- **Declared foreign-key recall** from `273/359 (76.0%)` to `330/359 (91.9%)` (`307/359` accepted, `23` suggested), with natural-key geography recall (`Mondial`) rising from `24/47 (51.1%)` to `46/47 (97.9%)`.
- **Hard false-positive precision on accepted edges** from `75.3%` (`86` non-symmetric false accepts, including `44` prefix-subset coincidences and `10` tiny-cardinality collisions) to `93.6%` (`21` non-declared accepts, of which `19` are genuine undeclared foreign keys or composite-FK components and only `2` are false positives - `99.4%` true semantic precision).
- **Single-column primary-key recovery (`find_key`)** from `150/183 (82.0%)` with `25` tables left keyless to `180/183 (98.4%)` with `0` tables left keyless.
- **Dirty lookup discovery** on `world_cities.country -> countries.name` (`96.7%` distinct containment, `13.9%` row orphans across `8` unmatched country strings) and `airports.country -> countries.name` (`83.1%` distinct containment, `32.7%` row orphans across `40` unmatched strings) from silent `Rejected` to `Suggested`, while still rejecting fact-to-fact joins and two-letter code collisions (`us_states.Abbreviation -> countries.alpha-2`).

## 1. Diagnosis of the current scoring pipeline

Dovetail's current relationship scorer (`relate.rs`, `evidence.rs`, `identifiers.rs`) couples three rigid mechanisms that fail on real-world natural-key lookup tables and dirty joins while still letting numeric prefix coincidences auto-accept:

1. **Ad-hoc label blacklisting (`EXCLUDED_KEY_LABELS`) blocks real keys and amplifies typing errors.** Auditing the 25 CTU databases under FineType `v0.6.64` shows `30/183 (16.4%)` of declared single-column primary keys and `60/359 (16.7%)` of declared foreign keys carry a parent label on `EXCLUDED_KEY_LABELS`, while `0/183` CTU primary keys match `IDENTIFIER_LEAVES`. Roughly half of the blocked keys are genuine natural lookup keys (`geography.location.country`, `geography.location.continent`, `geography.location.city`, `representation.text.entity_name`, `representation.text.word`, `datetime.component.year` on `seasons.year`); the other half are FineType mis-typings of integer IDs as `geography.address.full_address` (`Address.AddressID`), `geography.address.postal_code` (`publishers.pub_id`), `datetime.component.year` (`go_products.Product number`), or `datetime.epoch.unix_seconds` (`orders.orderNumber`). On the hard inclusion-dependency (IND) pool in CTU (`5,632` unique-parent pairs with distinct containment at least `0.70`), `!label_excluded` achieves a univariate ROC-AUC of **`0.4834`** - worse than chance.
2. **Rigid lexical and allowlist gates miss role-playing and natural-key joins.** Current `name_similarity` checks only `child.starts_with(singular(parent_table))` or exact column equality, pruning `37/359` declared CTU foreign keys (`28` of them role-playing suffixes, delimiter differences, or a `movies -> movy` singulariser bug such as `BillToAddressID -> AddressID`, `FromCurrencyCode -> CurrencyCode`, `Indicator Code -> INDICATOR_CODE`, `OwnerUserId -> users.Id`, and `movie_id -> movies.id`). Separately, `key_name_signal` awards only `0.20` to non-`*_id` parent columns such as `countries.name` or `river.Name`, capping confidence below `CONF_HIGH = 0.60` even with near-complete overlap (`world_cities.country -> countries.name` scores `0.41`).
3. **Row-level `ORPHAN_TOLERANCE = 0.05` silently rejects skewed dirty lookups.** Real-world entity and geography foreign keys follow heavy-tailed (Zipfian) frequency distributions. In `world_cities.csv` (33,237 rows) against `countries.csv` (249 rows), `236` of `244` distinct country strings match (`96.7%` distinct containment covering `94.8%` of parent rows), yet `8` naming mismatches - dominated by `"United States"` (`3,395` rows, `10.2%`) and `"United Kingdom"` (`859` rows, `2.6%`) - push the row-level orphan rate to `13.93%` (`4,629` rows), causing silent rejection.
4. **Unchecked value distributions allow prefix-subset coincidences to auto-accept.** Because current scoring inspects only distinct containment (`|C ∩ P| / |C|`) and never how matched values are distributed across the parent domain, current Dovetail auto-accepts `44` prefix-subset false positives in CTU, including `sakila`'s `film.rental_duration` (`{3, 4, 5, 6, 7}` days) -> `rental.rental_id` (`1..16,049`) and `AdventureWorks2014`'s `AddressType.AddressTypeID` (`1..6`) -> `Address.AddressID` (`1..32,521`), plus `10` tiny-cardinality `2`-value collisions in `sakila` (`customer.store_id -> store.address_id` and `store.manager_staff_id`).

## 2. Prior-art review

Relational foreign-key and join discovery has been studied extensively across database profiling and data-lake integration. The literature converges on four families of signals:

| Work | Venue | Core contribution | Key features / findings |
|---|---|---|---|
| **Bauckmann et al. (SPIDER)** | ICDE 2007 | Single-pass IND discovery, extended to partial INDs (pINDs) | Sort-merge containment check; partial INDs relax strict subsetting by counting distinct or tuple violations |
| **Rostin, Albrecht, Bauckmann, Naumann, Leser** | WebDB 2009 | First systematic feature study separating true FKs from accidental INDs | 10 features across IND graph (`MultiDependent`, `MultiReferenced`, `DependentAndReferenced`), instance statistics (`Coverage`, `OutOfRange`, `ValueLengthDifference`, `DistinctDependentValues`, distribution uniformity), and naming (`NameSimilarity`, `TypicalNameSuffix`) |
| **Zhang, Hadjieleftheriou, Ooi, Procopiuc, Srivastava** | PVLDB 2010 | Single- and multi-column FK discovery via the **Randomness Rule** | Models a true FK as a roughly uniform draw from its referenced PK rather than a narrow slice; measures dissimilarity with **Quantile Earth Mover's Distance (EMD)** over rank histograms |
| **Chen, Narasayya, Chaudhuri** | PVLDB 2014 | Fast interactive FK detection for self-service analytics | Combines approximate containment (inclusion-coefficient estimation via Beta-Mixture Models) with quantile summaries and distribution-aware pruning to keep interactive discovery sub-second |
| **Abedjan, Golab, Naumann** | VLDBJ 2015 | Comprehensive relational data-profiling survey | Formalises UCCs, INDs, and approximate/partial INDs under deletion semantics (orphans removed from child) vs insertion semantics (missing keys added to parent) |
| **Kruse, Papenbrock, Naumann (FAIDA)** | EDBT 2017 | Approximate IND discovery at scale | Uses probabilistic sketches (HyperLogLog) plus exact verification to scale IND pruning without missing true FKs |
| **Zhu, Nargesian, Pu, Miller (JOSIE)** | SIGMOD 2019 | Overlap set-similarity search across open tables | Benchmarks distinct-value containment (`|C ∩ P| / |C|`) as the primary joinability measure when table schemas are undocumented and values are noisy |
| **Jiang & Naumann (HoPF)** | J. Intell. Inf. Syst. 2020 | **Holistic** joint Primary Key (UCC) and Foreign Key (IND) discovery | Scores PK candidates by arity (`1/|X|`), average value length, ordinal column position, and inbound FK references; jointly resolves PKs and FKs with structural mutual-exclusivity rules (`88%` PK and `91%` FK recovery) |

Three lessons from the literature directly shape Dovetail's design:

- **Strict containment is neither sufficient nor necessary.** Small integer domains (`1..6`, `{3..7}`) are exact subsets of large surrogate keys (`1..19,614`), so containment alone needs distributional spread checks (Zhang et al. 2010; Rostin et al. 2009). At the same time, dirty real-world joins violate strict inclusion on a handful of distinct keys, so strict inclusion is too narrow for candidate surfacing (Bauckmann et al. 2007; Abedjan et al. 2015; Zhu et al. 2019).
- **PK discovery and FK discovery reinforce each other.** HoPF (Jiang & Naumann 2020) shows that identifying a table's primary key using structural signals (uniqueness, compactness, ordinal position, inbound references) rather than a domain blacklist simultaneously improves PK recovery and suppresses false FKs targeting non-PK columns (`store.address_id` when `store.store_id` is the PK).
- **Explainable factored scores fit Dovetail better than black-box classifiers.** Consistent with [table-roles.md](table-roles.md), every edge in Dovetail must carry named evidence values and an auditable reason sentence, and every measurement must run in DuckDB SQL over bounded or full tables.

## 3. Empirical feature benchmark

### 3.1 Benchmark suites

All candidate features were measured in DuckDB 2.0.1 over four suites:

1. **CTU Relational Corpus (25 databases, 321 tables):** All `370` single-column declared foreign keys (`3` self-references excluded; `8` empty-column pairs excluded -> `359` non-empty cross-table declared FKs) and `183` single-column declared primary keys, profiled with the cached FineType `v0.6.64` labels. The measured candidate pool contains `20,363` cross-table column pairs (union of all declared FKs, Dovetail's current candidate pool, and all same-type-family pairs with `parent_distinct_ratio >= 0.80`, `parent_distinct >= 2`, and `distinct_containment >= 0.50`).
2. **Real-world messy geography workspace (4 tables):** `world_cities` (33,237 rows), `countries` (249 rows), `airports` (7,698 rows), and `us_states` (51 rows), testing two real dirty natural-key joins (`world_cities.country -> countries.name`, `airports.country -> countries.name`), two fact-to-fact traps (`world_cities.country <-> airports.country`), and one two-letter code collision (`us_states.Abbreviation -> countries.alpha-2`).
3. **Dovetail regression fixtures:** `tests/relate-fixtures/build.sql` (cases `a` to `g`), `tests/relate-fixtures/identifier-keys.build.sql` (six LEI/ISIN registry tables: `entity_registry`, `security_registry`, `link`, `filings`, `instrument_ref`, `mixed_ref`, plus the inline UUID bare-`id` veto test `two_uuid_id_columns_do_not_pair_in_either_direction` in `crates/dovetail-core/tests/relate_semantic_keys.rs`), and `tests/role-fixtures/retail/build.sql`.
4. **Adversarial & dirty-join stress suite:** 10 synthetic traps (fact-to-fact `country`/`city`/`boolean`, unique float measures, unique timestamps, small integer prefix, unique long prose, unique person full names, clean and dirty natural-key controls) plus a Zipfian head-entity corruption sweep over a 200-entity, 20,000-row lookup.

### 3.2 Univariate feature discrimination on hard inclusion dependencies

To isolate which statistical features actually separate true foreign keys from accidental inclusions, we evaluated every feature on two CTU subsets: the **Hard IND pool** (`5,632` unique-parent pairs with `distinct_containment >= 0.70` and `parent_distinct >= 2`, containing `328` declared FKs and `5,304` non-FK inclusions) and the **Broad IND pool** (`7,020` pairs with `parent_distinct_ratio >= 0.80` and `distinct_containment >= 0.50`, `339` positives).

| Feature | Hard IND ROC-AUC | Hard IND PR-AUC | Broad IND ROC-AUC | Broad IND PR-AUC |
|---|---:|---:|---:|---:|
| Token-aware `name_similarity` (proposed) | **0.9634** | **0.6434** | **0.9623** | **0.6114** |
| Current `name_similarity` | 0.9192 | 0.5644 | 0.9188 | 0.5356 |
| **`1 - emd_distinct`** (Zhang et al. 2010 Quantile EMD) | **0.9120** | **0.2807** | **0.8934** | **0.1993** |
| `1 - emd_rows` (row-weighted Quantile EMD) | 0.9026 | 0.2490 | 0.8830 | 0.1809 |
| `1 - out_of_range` (Rostin 2009 / HoPF 2020) | 0.9003 | 0.2741 | 0.8805 | 0.1869 |
| `1 / (1 + len_mean_diff)` (Rostin value-length match) | 0.8970 | 0.2621 | 0.8855 | 0.1958 |
| `jaccard` (`|C ∩ P| / |C ∪ P|`) | 0.8635 | 0.3259 | 0.8537 | 0.2848 |
| `parent_coverage` (`|C ∩ P| / |P|`, Rostin / HoPF) | 0.8555 | 0.2381 | 0.8359 | 0.1681 |
| Current dovetail `confidence` | 0.8624 | 0.6062 | 0.8861 | 0.6073 |
| `1 / multi_dependent` (Rostin graph ambiguity) | 0.7718 | 0.1915 | 0.7444 | 0.1118 |
| `log1p(row_ratio)` (`n_child / n_parent`) | 0.6856 | 0.1003 | 0.6614 | 0.0752 |
| `distinct_containment` (`|C ∩ P| / |C|`) | 0.6637 | 0.0552 | 0.7063 | 0.0518 |
| `1 / (1 + parent_std_len)` (parent length spread) | 0.6502 | 0.1733 | 0.6517 | 0.1182 |
| `1 - child_top1_share` | 0.6419 | 0.0881 | 0.6471 | 0.0731 |
| `same_finetype_family` | 0.5770 | 0.0525 | 0.5563 | 0.0416 |
| `child_freq_kurtosis` (excess kurtosis of frequencies) | **0.5512** | **0.0733** | **0.5675** | **0.0605** |
| `child_freq_skewness` (skewness of frequencies) | **0.5505** | **0.0701** | **0.5590** | **0.0576** |
| `child_norm_entropy` (normalised Shannon entropy) | 0.5482 | 0.0626 | 0.5495 | 0.0525 |
| `parent_pos_score` (`1 / (pos + 1)`, HoPF) | 0.5439 | 0.0475 | 0.5313 | 0.0377 |
| `!label_excluded` (current `EXCLUDED_KEY_LABELS`) | **0.4834** | **0.0428** | **0.4902** | **0.0350** |
| `key_name_signal(parent)` (current parent spelling) | 0.3783 | 0.0376 | 0.3965 | 0.0315 |
| `log1p(multi_referenced)` (raw unpruned INDs) | 0.1361 | 0.0318 | 0.2284 | 0.0291 |

On the numeric-only subset of the Hard IND pool (`4,423` pairs, `175` declared FKs), comparing higher-order numeric value moments directly against rank-normalised Quantile EMD:

| Numeric feature (Hard numeric IND pool, `N = 4,423`, `pos = 175`) | ROC-AUC | PR-AUC |
|---|---:|---:|
| **`1 - emd_distinct`** (Quantile EMD) | **0.9403** | **0.2907** |
| `1 - out_of_range` | 0.9371 | 0.2827 |
| `parent_coverage` | 0.9109 | 0.2567 |
| `1 / (1 + |child_val_kurt - parent_val_kurt|)` (value kurtosis match) | 0.6451 | 0.0552 |
| `1 / (1 + |child_val_skew - parent_val_skew|)` (value skewness match) | 0.6366 | 0.0511 |
| `-|parent_val_kurt - (-1.2)|` (proximity to uniform kurtosis) | 0.4865 | 0.0395 |
| `parent_int_span_density` | 0.4187 | 0.0312 |

### 3.3 Why Quantile EMD wins and why kurtosis does not

- **Quantile EMD beats both `parent_coverage` and `kurtosis` for a clear mathematical reason.** Define the rank-normalised position of each distinct parent value $v \in P$ as $u(v) = (\operatorname{rank}_P(v) - 0.5) / |P| \in (0, 1)$, ordered numerically for numbers and lexicographically for strings. For the $m = |C \cap P|$ matched distinct child values sorted by rank $u_{(1)} < \dots < u_{(m)}$, the scaled 1D Wasserstein-1 distance to $\operatorname{Uniform}(0, 1)$ is:

  $$\text{EMD}_{\text{distinct}}(C, P) = \frac{2}{m} \sum_{i=1}^{m} \left| u_{(i)} - \frac{i - 0.5}{m} \right| \in [0, 1]$$

  A value near `0.0` means matched child values span the parent domain evenly; a value near `1.0` means they bunch into a narrow prefix or suffix.
  - Against **prefix-subset false positives**, `film.rental_duration` (`{3..7}`) inside `rental.rental_id` (`1..16,049`) scores `EMD = 0.999` and `AddressType.AddressTypeID` (`1..6`) inside `Address.AddressID` (`1..32,521`) scores `EMD = 1.000`.
  - Against **low-coverage true samples**, `ccs.transactions_1k.CustomerID -> customers.CustomerID` references only `1.6%` of customers (`parent_coverage = 0.016`), so a coverage cut-off would drop it, yet its `517` customers span the full customer range and score **`EMD = 0.200`**.
  - Against **natural-key lookups**, `world_cities.country -> countries.name` scores **`EMD = 0.012`** and `airports.country -> countries.name` scores **`EMD = 0.047`**, because Quantile EMD works identically on strings and integers.
- **Why skewness and kurtosis add little discriminative power.** Excess kurtosis and skewness are **location- and scale-invariant**: a small uniform integer attribute `{3, 4, 5, 6, 7}` has the exact same skewness (`0.0`) and nearly identical excess kurtosis (`-1.3`) as a 16,049-row sequential primary key (`-1.2`), so moment matching cannot detect prefix bunching (`ROC-AUC 0.645` vs `0.940` for EMD). Similarly, child frequency-distribution kurtosis (`ROC-AUC 0.551`) cannot separate foreign keys from coincidences because real foreign keys legitimately span uniform 1:1 mappings, moderate Poisson-like transaction counts, and extreme Zipfian power laws (`world_cities.country`).
- **Where frequency skew matters:** Frequency skew does not help accept or reject a candidate join. It matters for **dirty-join tolerance**, where Zipfian frequency skew amplifies a small distinct-key mismatch into a large row-level orphan rate (Section 4.3).
- **Why raw `multi_referenced` is inverted (`ROC-AUC 0.1361`):** Before distributional pruning, large surrogate keys (`Address.AddressID`, `SalesOrderID`) are supersets of dozens of small integer attribute columns, giving them artificially huge raw in-degrees. Graph degree features are only valid *after* distributional and key-likeness filtering (as in HoPF).
- **Known limitation of the Randomness Rule:** Legitimate **temporal suffixes** (`ErgastF1`: `pitStops.raceId -> races.raceId`, recorded only from 2011 onward, `EMD = 0.854`) and **supertype-partitioned subtypes** (`AdventureWorks2014`: `Employee`/`Store`/`Vendor.BusinessEntityID -> BusinessEntity.BusinessEntityID`, contiguous ID blocks, `EMD = 0.857` to `0.985`) legitimately cluster in a sub-range of an auto-incrementing parent key. Handling high EMD as a **demotion to `Suggested` on exact column-name matches** and a **rejection on non-exact matches** (Section 4.2) preserves both precision and recall.

## 4. Concrete scoring proposal

The proposal replaces ad-hoc blacklists and row-only orphan gates with four cleanly factored components, all measurable in DuckDB SQL and scored by a pure Rust function (`edge_from_evidence`) plus an optional holistic disambiguation pass (`M2`).

### 4.1 Replacing `EXCLUDED_KEY_LABELS` and narrow `IDENTIFIER_LEAVES`

Instead of a domain blacklist of `30+` FineType labels, classify columns into three structural/semantic roles:

1. **Structural non-key filter (replaces `EXCLUDED_KEY_LABELS`):** Exclude only columns that are structurally unsuitable as single-column join keys:
   - SQL type in `{bool, float}` (per `relate::type_family`) or temporal SQL types (`DATE`, `TIME`, `TIMETZ`, `TIMESTAMP`, `TIMESTAMPTZ`). Note: `relate::type_family` (`crates/dovetail-core/src/relate.rs`) currently maps `DATE`, `TIME`, `TIMESTAMP`, and `UUID` alike to `"other"`, so the implementation should add a dedicated `is_temporal_sql_type(ty)` predicate rather than altering `type_family` (or audit every `type_family` caller in `relate.rs`, `evidence.rs`, `combine.rs`, and `enrich.rs` if extending `type_family`).
   - Long free text measured directly from the data: `parent_avg_len > 64` characters.
   - Measure or continuous-instant FineType labels (`finance.currency.amount*`, `finance.rate.*`, `representation.numeric.decimal_number*`, `scientific_notation`, `percentage`, `si_number`, `file_size`, `representation.scientific.*`, `geography.coordinate.*`, `representation.boolean.*`, `datetime.timestamp.*`, `datetime.time.*`, `datetime.epoch.*`) applied **only when the SQL type is not integer**, preventing a FineType mis-typing of an integer ID (such as `orders.orderNumber` typed as `unix_seconds` or `Product number` typed as `year`) from vetoing a real key.
   - **Never blacklist** geographic names (`country`, `region`, `continent`, `city`), entity names (`entity_name`, `word`), postal codes, or usernames.
2. **Two-tier semantic agreement (extends `IDENTIFIER_LEAVES` without admitting shape-only regexes):**
   - **Tier 1 (`IDENTIFIER_LEAVES`, unchanged 15 substantiated leaves):** Checksum-anchored or structurally exclusive identifiers (`lei`, `isin`, `iban`, `uuid`, `email`, `doi`, etc.). Exact agreement yields `semantic_similarity = 1.0`, grants `SEMANTIC_KEY_FLOOR = 0.85` on parent key-likeness regardless of column name, and disagreement against another label continues to demote `Accepted -> Suggested` (never prunes).
   - **Tier 2 (`DOMAIN_KEY_LEAVES`, specific real-world lookup domains only):** Exact agreement on a real-world domain leaf (`geography.location.{country, country_code, continent, region, state, state_code, city}`, `geography.transportation.{iata_code, icao_code}`, `finance.currency.currency_code`, `identity.person.username`) yields `semantic_similarity = 0.75`. Generic syntax leaves (`representation.identifier.numeric_code`, `increment`, `alphanumeric_id`) stay **out** of Tier 2: our ablation confirmed admitting `representation.identifier.*` adds `+118` false positives across CTU because unrelated integer/code columns share those shapes. Tier-2 disagreements do not trigger mismatch demotion, avoiding false demotions when FineType labels a 3-letter code column differently across tables.
3. **Statistical natural-key credit on `parent_key_likeness`:** Starting from `pk_sig = key_name_signal(parent.column)` floored at `0.85` for Tier-1 identifiers, a **unique** non-excluded parent also earns `pk_sig = max(pk_sig, 0.85)` when any one of three statistical natural-key conditions holds:
   - **Table-named lookup key:** The normalised child column name matches the singular parent table name (e.g., `world_cities.country -> countries.name`, `encompasses.Continent -> continent.Name`, `geo_river.River -> river.Name`), `parent_distinct >= 4`, and either parent values are compact (`parent_avg_len <= 32` and `parent_space_rate <= 0.60`) or the column sits in the first two columns (`parent_pos <= 1`).
   - **Shared Tier-2 domain key:** `semantic_similarity >= 0.75`, `parent_distinct >= 10`, and parent values are compact (`parent_avg_len <= 32`, `parent_space_rate <= 0.60`).
   - **Exact-name compact key:** Case-insensitive exact column name match, `parent_distinct >= 8`, `distinct_containment >= 0.90`, and key-shaped values (`parent_space_rate <= 0.10` and `parent_std_len <= 1.5`). This handles `orders_e.sku -> products_e.sku`, `dept_emp.dept_no -> departments.dept_no` (`9` departments), `races.year -> seasons.year`, and `go_1k.Product number -> go_products.Product number`, while still rejecting small unique attributes (`stores_f.city`, `3` values) and multi-word person names (`people_g.full_name`, `space_rate = 1.0`).
   - Then `parent_key_likeness = 0.6 * pk_sig + 0.4 * parent_distinct_ratio`. Because `parent_distinct_ratio` is near zero on repeating columns (`0.007` on `world_cities.country`, `0.031` on `airports.country`), fact-to-fact joins between two non-unique columns score near `0.10` and are always rejected.

### 4.2 Token-aware lexical similarity, own-PK veto, and pairwise confidence (`M1`)

1. **Token-aware `name_similarity`:** Split `snake_case`, `camelCase`, `kebab-case`, spaces, and trailing role-playing indices (`_1`, `_2`, `Country1`), fixing the `movies -> movy` singulariser bug. Award:
   - `0.90` for canonical `<parent_table_singular>_id` (`customer_id -> customers.id`, `movie_id -> movies.id`).
   - `0.85` for exact normalised column name with key suffix (`Indicator Code == INDICATOR_CODE`, `connection_type_id_1 == connection_type_id`), role-playing suffix matching all tokens of a multi-token parent column (`BillToAddressID -> AddressID`, `FromCurrencyCode -> CurrencyCode`, `manager_staff_id -> staff_id`), role-playing `<parent_table> + key_suffix` (`OwnerUserId -> users.Id`), or `<parent_table>` prefix with key suffix (`CountryCode -> Country.Code`).
   - `0.75` when the normalised child column equals the singular parent table name (`world_cities.country -> countries.name`, `borders.Country1 -> country.Code`).
   - `0.70` for exact normalised non-key column name (`sku == sku`); `0.60` for `<parent_table>` prefix without key suffix or short role-playing abbreviations (`end_a -> end_form_id`).
   - **No loose single-token Jaccard:** our ablation showed single-token overlap creates false joins between distinct tables sharing a generic word (`loyalty_visits.visit_id -> member_visits.member_visit_id`).
2. **Generalised own-table surrogate-PK veto:** Extend Dovetail's bare-`id` child veto (`child.column == "id"`) to any **unique** child column named `<own_table_singular>_id` when targeting a *differently named* parent column (e.g., `member_visits.member_visit_id -> loyalty_visits.visit_id` and `constructorResults.constructorResultsId -> results.resultId`). Shared 1:1 subtype keys (`Employee.BusinessEntityID -> Person.BusinessEntityID`, same column name) remain unaffected.
3. **Pairwise confidence formula (`M1`):**

   $$\text{pair\_sim} = \max(\text{name\_similarity},\; \text{semantic\_similarity})$$

   $$\text{emd\_score} = \begin{cases} 0.85 & \text{if } |C \cap P| \le 2 \\ \max\!\left(0,\; 1 - \dfrac{\max(0,\; \text{EMD}_{\text{distinct}} - 0.15)}{0.85}\right) & \text{if } |C \cap P| \ge 3 \end{cases}$$

   $$\text{prefix\_damp} = \begin{cases} 1.0 & \text{if } |C \cap P| \le 2 \text{ or } \text{EMD}_{\text{distinct}} \le 0.65 \\ \dfrac{1 - \text{EMD}_{\text{distinct}}}{0.35} & \text{if } |C \cap P| \ge 3 \text{ and } \text{EMD}_{\text{distinct}} > 0.65 \end{cases}$$

   $$\text{len\_score} = \frac{1}{1 + 0.5 \cdot |\bar{L}_C - \bar{L}_P|}, \qquad \text{dist\_score} = 0.7 \cdot \text{emd\_score} + 0.3 \cdot \text{len\_score}$$

   $$\text{confidence} = \bigl(0.40 \cdot \text{pair\_sim} + 0.40 \cdot \text{distinct\_containment} + 0.20 \cdot \text{dist\_score}\bigr) \cdot \text{parent\_key\_likeness} \cdot \text{prefix\_damp}$$

   **Range-clustered exact-name review rule:** If an edge with an exact column-name match, `orphan_count == 0`, and `parent_unique == true` is pushed below `CONF_HIGH = 0.60` *solely* by `EMD_distinct > 0.65` (so its un-damped score clears `0.60`), surface it as `Suggested` (never `Accepted`) with an explicit reason naming the high quantile EMD. This recovers legitimate temporal suffixes (`pitStops.raceId -> races.raceId`) and supertype partitions (`Employee.BusinessEntityID -> Person.BusinessEntityID`) while still rejecting non-exact prefix coincidences (`film.rental_duration -> rental.rental_id`, `AddressTypeID -> AddressID`). Note that `relate::demote_on_mismatch` currently returns early whenever `status != EdgeStatus::Accepted`; it must be updated so that when an edge is already `Suggested` via this EMD rule and `evidence.semantic_mismatch` is true, the semantic-mismatch reason naming both types is still appended rather than silently dropped.

### 4.3 Two-axis dirty-join tolerance (`ORPHAN_TOLERANCE`)

1. **`Accepted` stays strictly orphan-free:** `orphan_count == 0` AND `parent_unique == true` AND `confidence >= 0.60` AND `!semantic_mismatch`. Generated DDL constraints and verified relationships never tolerate missing parent keys.
2. **`Suggested` uses a two-axis gate (row-level OR skew-invariant distinct-value):** A high-confidence (`confidence >= 0.60`) candidate with orphans surfaces as `Suggested` when **either**:
   - `row_orphan_rate <= 0.05` (existing minor-orphan tolerance, covering small tables with isolated typos), **or**
   - `distinct_containment >= 0.80` AND `EMD_distinct <= 0.40` AND `parent_distinct >= 10` AND `overlap_distinct >= 5` (skew-invariant dirty lookup tolerance).
3. **Explicit unmatched counts on every edge:** Keep the existing `value_overlap` (`valueOverlap` in Frictionless) wire field, which already measures skew-invariant distinct containment (`overlap_distinct / child_distinct`), and keep `row_orphan_rate` derived from `orphan_count / child_total` (already carried by `Verification` and Ossie `Relationship.evidence`). Add `orphan_distinct` (`child_distinct - overlap_distinct`) and `emd_distinct` to `EdgeEvidence`, and expose `orphan_distinct` (`orphanDistinct`), `parent_coverage` (`parentCoverage`, derived as `overlap_distinct / parent_distinct`), and `emd_distinct` (`emdDistinct`) on `relate::Evidence`, Frictionless `foreignKeys.evidence`, Ossie `Relationship.evidence`, and `dovetail_relate`. Format dirty `Suggested` reasons to state both figures explicitly (for example: `"4,629 unmatched rows (13.9%) across 8 of 244 distinct values"`).

### 4.4 Holistic PK scoring and disambiguation (`M2`, HoPF-inspired)

Two lightweight database-level rules run after `M1` pairwise scoring, reusing measurements already in memory:

1. **HoPF-style `find_key` (table primary-key discovery):** Drop `EXCLUDED_KEY_LABELS` from `find_key`; filter unique non-null columns only by the structural non-key filter (Section 4.1), then pick the column maximising:

   $$\text{pk\_score}(c) = 2.0 \cdot \mathbb{I}[\text{pointed\_at}(c)] + 1.0 \cdot \mathbb{I}[c \in \text{Tier1}] + 0.8 \cdot \text{key\_name\_signal}(c) + \frac{0.5}{\text{pos}(c) + 1} + \frac{0.3}{1 + \bar{L}_c / 10}$$

2. **Two holistic FK disambiguation rules:**
   - **Same-table non-PK collision suppression:** When one child column has multiple `Accepted` edges targeting different columns of the *same* parent table and one of them is that table's top PK candidate, reject the non-PK edges (eliminating `sakila`'s `customer.store_id -> store.address_id` and `store.manager_staff_id` when `store.store_id` matches).
   - **Transitive / secondary-table demotion:** When one child column has `Accepted` edges to both a root entity PK (`Product.ProductID`, `country.Code`, `film.film_id`) and a secondary/1:1 table whose own key is an `Accepted` FK to that root (`ProductProductPhoto.ProductID`, `economy.Country`, `film_text.film_id`), keep the root entity PK `Accepted` and reject (or demote) the transitive copy. Note an Ossie full-pass interaction: `ossie::verify::verify_full` (`crates/dovetail-core/src/ossie/verify.rs`) currently re-scores each relationship individually via `edge_from_evidence` without database-wide `M2` disambiguation, so a transitive 1:1 target merely *demoted* to `Suggested` (`Grade::Possible`) in the sample pass would be silently promoted back to `Grade::Likely` in the full pass unless `M2` disambiguation also runs in `verify_full` or transitive 1:1 targets are rejected during discovery.

## 5. Benchmark results and ablations

### 5.1 CTU 25-database ablation study (`359` non-empty cross-table declared FKs)

Because some CTU schemas contain genuine undeclared FKs and symmetric 1:1 reverse edges (for example, `Address.AddressID <-> BusinessEntityAddress.AddressID`), we report both total non-declared accepts (`ND-Acc`) and **Hard FPs** (non-declared accepts excluding reverses of declared 1:1 FKs and sibling 1:1 shared PKs), along with prefix-subset (`EMD >= 0.70` or `OutOfRange >= 0.80`) and tiny-cardinality (`<= 5` distinct) false-positive counts.

| Variant | Declared Acc | Declared Acc+Sug | ND-Acc (`HardFP`) | Prefix / Tiny FP | Hard-FP Prec | Hard-FP F1 | Excl-Label FKs | `Mondial` FKs |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **M0: Current dovetail (baseline)** | 262/359 (73.0%) | 273/359 (76.0%) | 118 (`86`) | `44` / `10` | 75.3% | 74.1% | 24/60 (40.0%) | 24/47 (51.1%) |
| **M1: Proposed pairwise scorer** | 311/359 (86.6%) | 322/359 (89.7%) | 155 (`114`) | `6` / `11` | 73.2% | 79.3% | 53/60 (88.3%) | 46/47 (97.9%) |
| **M2: M1 + HoPF holistic disambig.** | 307/359 (85.5%) | 322/359 (89.7%) | 39 (`21`) | `1` / `0` | **93.6%** | **89.4%** | 53/60 (88.3%) | 46/47 (97.9%) |
| **M2 + EMD-demote on exact-name** | 307/359 (85.5%) | **330/359 (91.9%)** | 39 (`21`) | `1` / `0` | **93.6%** | **89.4%** | 53/60 (88.3%) | 46/47 (97.9%) |
| M1 without Quantile EMD | 321/359 (89.4%) | 332/359 (92.5%) | 196 (`155`) | `46` / `11` | 67.4% | 76.9% | 53/60 (88.3%) | 46/47 (97.9%) |
| M1 without enhanced naming | 284/359 (79.1%) | 295/359 (82.2%) | 151 (`110`) | `6` / `10` | 72.1% | 75.4% | 51/60 (85.0%) | 46/47 (97.9%) |
| M1 without natural-key credit | 275/359 (76.6%) | 286/359 (79.7%) | 89 (`57`) | `6` / `11` | 82.8% | 79.6% | 28/60 (46.7%) | 24/47 (51.1%) |
| M1 without Tier-2 domain sem. | 308/359 (85.8%) | 319/359 (88.9%) | 152 (`111`) | `6` / `11` | 73.5% | 79.2% | 51/60 (85.0%) | 46/47 (97.9%) |

**Audit of the `21` remaining non-declared `HardFP` edges in M2:** `19` of the `21` are genuine undeclared foreign keys or single-column components of declared composite FKs (including `ccs.transactions_1k.{CustomerID, GasStationID, ProductID}`, `GOSales.go_daily_sales.{Product number, Retailer code}`, `PremierLeague.Actions.{Team1, Team2} -> Teams.Name`, `Mondial.lake.River -> river.Name`, `lahman_2014.teams.franchID -> teamsfranchises.franchID`, `AdventureWorks2014.SalesOrderDetail.{ProductID, SpecialOfferID}`, and `TransactionHistoryArchive.ProductID`). Only **2** across all 25 databases are semantic false positives: `Basketball_men.awards_coaches.coachID -> players.playerID` (all 46 awarded coaches were former players) and `Chinook.Invoice.BillingPostalCode -> Customer.PostalCode` (customer postal codes happen to be unique in the 59-row table).

**Audit of the `29` remaining missed declared FKs in `M2 + EMD-demote`:**
- `20` point to **non-unique parent columns** (composite primary keys in `lahman_2014` and `Hockey`, such as `batting.teamID -> teams.teamID` where `teams` has one row per team-year and `parent_distinct_ratio = 0.05`).
- `5` have **completely unrelated column names** and generic integer/text types (`BillOfMaterials.ComponentID -> Product.ProductID`, `Document.Owner -> Employee.BusinessEntityID`, `Customer.SupportRepId -> Employee.EmployeeId`, `politics.Dependent -> country.Code`, `Orders.ShipVia -> Shippers.ShipperID`).
- `2` have non-exact range-clustered subsets (`PurchaseOrderHeader.EmployeeID -> Employee.BusinessEntityID`, `BusinessEntityContact.PersonID -> Person.BusinessEntityID`) and `2` sit just below `0.60` (`classicmodels.customers.salesRepEmployeeNumber`, `products.productLine` with `7` distinct values below the `8`-value floor).

**`Suggested` volume trade-off:** Baseline `M0` produces `129` non-declared `Suggested` edges across CTU; `M1` produces `234` (reflecting the relaxed dirty-join gate); `M2` adds `104` demoted transitive 1:1 targets (e.g., `63` `Mondial` edges pointing at `economy.Country` / `politics.Country` when `country.Code` is already accepted), and `EMD-demote` adds `32` range-clustered pairs. Rejecting (rather than demoting) transitive 1:1 targets once a root entity PK is accepted eliminates those `104` duplicate suggestions with zero loss in declared recall.

### 5.2 Primary-key recovery (`find_key`, 183 CTU single-column PKs)

| Method | Exact PK recovery | Tables left with no key |
|---|---:|---:|
| Current `find_key` (with `EXCLUDED_KEY_LABELS`) | 150 / 183 (82.0%) | 25 |
| Proposed HoPF-style `find_key` (structural filter + scored rank) | **180 / 183 (98.4%)** | **0** |

### 5.3 Real-world geography workspace and dirty-join sensitivity

| Candidate edge | True FK? | `parent_uniq` | Distinct cont. | Row orphan rate (rows / vals) | Quantile EMD | Current (`M0`) | Proposed (`M2`) |
|---|---|---|---:|---:|---:|---|---|
| `world_cities.country -> countries.name` | Yes (dirty) | Yes (`249`) | `0.967` | `13.9%` (`4,629` / `8` unm) | `0.012` | Rejected (`0.41`) | **Suggested (`0.80`)** |
| `airports.country -> countries.name` | Yes (dirty) | Yes (`249`) | `0.831` | `32.7%` (`2,515` / `40` unm) | `0.047` | Rejected (`0.37`) | **Suggested (`0.73`)** |
| `world_cities.country -> airports.country` | No (fact-fact) | No (`0.03`) | `0.811` | `10.8%` (`3,603` / `46` unm) | `0.024` | Rejected (`0.10`) | **Rejected (`0.11`)** |
| `airports.country -> world_cities.country` | No (fact-fact) | No (`0.01`) | `0.835` | `10.6%` (`818` / `39` unm) | `0.034` | Rejected (`0.09`) | **Rejected (`0.10`)** |
| `us_states.Abbreviation -> countries.alpha-2` | No (2-char trap) | Yes (`249`) | `0.510` | `49.0%` (`25` / `25` unm) | `0.120` | Pruned (`0.13`) | **Pruned (`0.00`)** |

Synthetic Zipfian dirty-join sweep (200-entity lookup, 20,000 child rows with Zipf exponent `1.2`, corrupting the top-`k` most frequent keys):

| Top-`k` mismatched keys | Distinct containment | Row orphan rate | Current `5%` row gate | Proposed two-axis gate (`d_cont >= 0.80`) |
|---|---:|---:|---|---|
| `k = 0` (clean) | `1.000` (`0/200`) | `0.0%` (`0`) | Accepted | **Accepted (`0.82`)** |
| `k = 1` (single top entity typo) | `0.995` (`1/200`) | `25.9%` (`5,182`) | Rejected | **Suggested (`0.82`)** |
| `k = 3` (like US/UK/NL mismatch) | `0.985` (`3/200`) | `44.1%` (`8,825`) | Rejected | **Suggested (`0.81`)** |
| `k = 10` | `0.950` (`10/200`) | `64.0%` (`12,789`) | Rejected | **Suggested (`0.80`)** |
| `k = 40` (boundary) | `0.800` (`40/200`) | `83.1%` (`16,616`) | Rejected | **Suggested (`0.75`)** |
| `k = 60` (too noisy) | `0.700` (`60/200`) | `87.9%` (`17,567`) | Rejected | **Rejected (`0.71`)** |

### 5.4 Dovetail regression fixtures and adversarial stress suite

- **`tests/relate-fixtures/build.sql` (cases `a` to `g`):** `7/7` exact match (`orders.customer_id -> customers.id` accepted `0.96`, `orders_e.sku -> products_e.sku` accepted `0.82`, `products.category_id -> categories.id` suggested `0.86`, `shipments.order_id -> orders.id` rejected because `distinct_containment = 0.667 < 0.80`, `widget_flags.active` rejected `0.00`, `stores_f.city` rejected `0.47`, `people_g.full_name` rejected `0.47`).
- **`tests/role-fixtures/retail/build.sql`:** `100%` exact match on all non-sibling accepted edges; zero false accepts introduced (the generalised own-table surrogate-PK veto cleanly drops `member_visits.member_visit_id -> loyalty_visits.visit_id`).
- **`tests/relate-fixtures/identifier-keys.build.sql` and `crates/dovetail-core/tests/relate_semantic_keys.rs`:** `link.lei`, `link.isin`, and `filings.entity_ref -> entity_registry.lei` all accept at `0.91`; the inline UUID bare-`id` veto test (`two_uuid_id_columns_do_not_pair_in_either_direction`) stays pruned under the bare-`id` rule.
  - **Compatibility interaction on `mixed_ref.security_ref -> instrument_ref.security_ref`:** The fixture stacks `45` 20-char LEIs (starting with ASCII digits) ahead of `555` 12-char ISINs (starting with letters), producing both `parent_std_len = 2.11 > 1.5` and `EMD_distinct = 0.938` (`prefix_damp = 0.177`, damping `confidence` to `~0.11`). Under Section 4.2, that affects three existing assertions: `a_semantic_mismatch_demotes_to_suggested_and_never_prunes` (`relate_semantic_keys.rs:170-174`) asserts both `edge.confidence >= CONF_HIGH` and the semantic-mismatch reason, so updating `relate::demote_on_mismatch` alone is not enough when `prefix_damp` lowers `edge.confidence` below `0.60`; and `tests/relate-fixtures/identifier-keys.manifest.json` asserts untyped acceptance in both `expected_edges[3].status_before == "accepted"` (checked by `identifier_typing_moves_every_fixture_edge_to_its_expected_status`) and `accepted_without_typing`.
  - **Resolution options for Stage 2:** Either (a) keep the 45-LEI insertion-order prefix required by `the_descriptor_and_the_gate_agree_about_every_column` while using letter-prefixed LEIs that interleave lexicographically with the ISINs (so `EMD_distinct` no longer triggers prefix damping, and retaining `parent_key_shaped` for untyped exact-name parents), or (b) update those test and manifest assertions so range-clustered prefix subsets are held to `Suggested` even without typing, and update `demote_on_mismatch` to append mismatch reasons onto EMD-demoted edges.
- **Adversarial 10-case stress suite:** `10/10` pass. Fact-to-fact `country`/`city`/`boolean`, unique float `amount`, unique `TIMESTAMP`, small integer prefix `order_priority -> order_id`, unique long prose `summary`, and unique person `full_name` are all rejected; both clean (`accepted`, `0.82`) and 12%-row-orphan dirty (`suggested`, `0.80`) natural-key country lookups succeed.

## 6. DuckDB measurement plan and performance

All new edge measurements fit into one DuckDB SQL query template per `(child, parent)` candidate pair (or batched per child column over `overlap_sql` in `evidence.rs`), using the full parent relation in the sampled Ossie pass just as `parent_key` already does. Replace `<parent_col>`, `<parent_full_rel>`, `<child_col>`, and `<child_rel>` with the quoted identifiers:

```sql
WITH p_ranked AS (
    SELECT <parent_col> AS v,
           (row_number() OVER (ORDER BY <parent_col>) - 0.5) / count(*) OVER () AS u
    FROM (SELECT DISTINCT <parent_col> FROM <parent_full_rel> WHERE <parent_col> IS NOT NULL)
),
c_grp AS (
    SELECT <child_col> AS v, count(*) AS cnt
    FROM <child_rel> WHERE <child_col> IS NOT NULL
    GROUP BY <child_col>
),
joined AS (
    SELECT c.v, c.cnt, p.u FROM c_grp c LEFT JOIN p_ranked p ON c.v = p.v
),
matched AS (
    SELECT u, (row_number() OVER (ORDER BY u) - 0.5) / count(*) OVER () AS q
    FROM joined WHERE u IS NOT NULL
)
SELECT
    (SELECT count(*) FROM joined WHERE u IS NOT NULL) AS overlap_distinct,
    (SELECT CAST(coalesce(sum(cnt), 0) AS BIGINT) FROM joined WHERE u IS NULL) AS orphan_rows,
    (SELECT count(*) FROM joined WHERE u IS NULL) AS orphan_distinct,
    (SELECT coalesce(2.0 * avg(abs(u - q)), 1.0) FROM matched) AS emd_distinct;
```

Per-column `avg_len`, `std_len`, and `space_rate` are computed once per column during `column_evidence` as deterministic single-pass aggregates over all distinct non-null values in the column's measured relation (which in a sampled Ossie session is already the deterministic fixed-seed, single-threaded `SAMPLE_ROWS` sample `Session::over` creates - never an unordered `LIMIT`, which would break byte-identical run-to-run determinism). `p_ranked` can be cached per parent column across children. Measured median wall-clock latency in DuckDB 2.0.1 (5 runs):

- `world_cities` (33,237 rows) `.country` -> `countries` (249 rows) `.name`: **`1.4` to `1.7 ms`**.
- `stats_CEB.posts` (91,976 rows) `.OwnerUserId` -> `users` (40,325 rows) `.Id`: **`4.3` to `4.6 ms`**.

## 7. Staged implementation plan (for review before code changes)

1. **Stage 1 - Column and edge measurements (`evidence.rs` and sibling callers):** Add `avg_len`, `std_len`, `space_rate`, and `ordinal_pos` to `ColumnEvidence`, and `orphan_distinct` and `emd_distinct` to `EdgeEvidence` (computed deterministically in DuckDB SQL, with both `memory.column_evidence` via `evidence::write_column_evidence` and `memory.edge_evidence` columns updated). Update every sibling constructor and consumer: `relate::bare_column_evidence`, `combine::view_column_evidence`, `combine::carry_snapshot_keys` (which clones `EdgeEvidence` and calls `needs_key_shape`), `ossie::project::read_evidence` (which reads `ColumnEvidence` back from `memory.main.column_evidence`), `ossie::verify::column_evidence` (reading `ordinal_pos` from the dataset schema rather than its two-column slice), and `ossie::wire::finite_relationship` (clamping new `f64` fields). Keep existing `value_overlap` (`valueOverlap`) as the distinct-containment wire key, and expose `orphan_distinct` (`orphanDistinct`), `parent_coverage` (`parentCoverage`), and `emd_distinct` (`emdDistinct`) on `relate::Evidence`, Frictionless `foreignKeys.evidence`, Ossie `Relationship.evidence`, and `dovetail_relate`.
2. **Stage 2 - Pairwise statistical scorer (`relate.rs`, `identifiers.rs`):** Add `is_temporal_sql_type` and the structural non-key filter (leaving `EXCLUDED_KEY_LABELS` in place only until Stage 3 migrates its remaining two callers, or migrating `find_key` and `self_references` together), add `DOMAIN_KEY_LEAVES`, upgrade `name_similarity` and `singularise`, add the own-table surrogate-PK veto, adopt the `M1` Quantile EMD + length-alignment confidence formula with exact-name EMD demotion, update `demote_on_mismatch` to append semantic-mismatch reasons onto already-`Suggested` edges, and switch `assign_status` to the two-axis dirty-join gate (`row_orphan_rate <= 0.05` OR `distinct_containment >= 0.80` with `emd_distinct <= 0.40`, `parent_distinct >= 10`, `overlap_distinct >= 5`). Reconcile the `mixed_ref.security_ref -> instrument_ref.security_ref` assertions (`edge.confidence >= CONF_HIGH` in `relate_semantic_keys.rs`, plus `expected_edges[3].status_before` and `accepted_without_typing` in `tests/relate-fixtures/identifier-keys.manifest.json`, either by interleaving letter-prefixed LEIs in the fixture or updating those assertions), and add regression tests for `world_cities x countries`, `airports x countries`, fact-to-fact traps, and prefix-subset traps (`rental_duration -> rental_id`).
3. **Stage 3 - Holistic PK scoring and disambiguation (`evidence.rs`, `relate.rs`, `ossie/verify.rs`):** Migrate both `evidence::find_key` (to the HoPF-scored PK selector) and `evidence::self_references` off `relate::label_excluded`, then delete `EXCLUDED_KEY_LABELS`. Add `M2` same-table non-PK suppression and transitive-parent suppression, wiring `M2` into `ossie::verify::verify_full` if transitive targets are demoted rather than rejected so the full pass cannot promote them back. Re-run tier-1 (`role_eval_harness`), tier-2 (`role_corpus_eval` across all 25 CTU databases), and tier-3 (`GitTables`) evals and commit refreshed `tests/role-corpus/RESULTS.md` baselines, checking downstream role accuracy alongside join recall and precision.

## 8. Open questions for review

1. **Pairwise (`M1`) first vs full holistic (`M2`) in one pass:** `M1` alone lifts declared recall from `76.0%` to `89.7%` and solves the natural-key and dirty-join gaps inside `edge_from_evidence`, whereas adding `M2` holistic disambiguation is what raises Hard-FP precision from `73.2%` to `93.6%` (`89.4%` F1). Recommendation: land Stage 1 + Stage 2 (`M1`) and Stage 3 (`M2` + HoPF `find_key` + `self_references`) as consecutive PRs so each can be measured cleanly against `tests/role-corpus/RESULTS.md`.
2. **Transitive 1:1 targets (`M2`):** When a child column matches both a root entity PK (`country.Code`, `Product.ProductID`) and a 1:1 companion table (`economy.Country`, `ProductProductPhoto.ProductID`), should `M2` **reject** the transitive copy (keeping `Suggested` noise low and avoiding any `ossie::verify::verify_full` re-promotion hazard) or **demote** it to `Suggested` (keeping all mathematically valid joins visible, which also requires running `M2` inside `verify_full`)? Recommendation: reject when the root target is `Accepted` and owns the key name, and demote to `Suggested` (with `M2` wired into `verify_full`) only when neither table clearly dominates.
3. **Row-orphan ceiling on dirty joins:** The two-axis gate above sets no hard upper bound on `row_orphan_rate` when `distinct_containment >= 0.80` and `EMD_distinct <= 0.40` (so a Zipfian dataset where `"United States"` alone is `40%` of rows still surfaces as `Suggested`). If downstream consumers prefer a hard row-orphan ceiling (for example, `row_orphan_rate <= 0.50`), both `world_cities -> countries` (`13.9%`) and `airports -> countries` (`32.7%`) still clear it with comfortable margin.

## See also

- [Dovetail README](../README.md) for installation, quick start, and command summary
- [Table roles](table-roles.md) for how verified foreign keys feed table role scoring
- [meridian.online/docs/dovetail](https://meridian.online/docs/dovetail) for the product overview and walkthrough
