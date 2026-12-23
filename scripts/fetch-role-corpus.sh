#!/usr/bin/env bash
# Fetch the role corpus's tiers 2 and 3, and the nested sets, into
# DOVETAIL_CORPUS: one Parquet file per table for the tiers, the source files
# as published for a nested set (a region's rows, for overture_places; joined
# into one, for edgar_company_facts). The data is not committed; its answer keys
# are, under tests/role-corpus/.
#
#   DOVETAIL_CORPUS=DIR [GITTABLES_DIR=DIR] scripts/fetch-role-corpus.sh [ctu] [gittables] [brewtrend] [overture_places] [github_archive] [edgar_company_facts] [fhir_bulk] [openfda_events]
#
# With no arguments it fetches the two tiers; a nested set is fetched only when
# named. Writes, under DOVETAIL_CORPUS:
#
#   ctu/<db>/<table>.parquet     every base table of each database in CTU_DBS,
#                                copied from the CTU Prague Relational Dataset
#                                Repository (guest access) with no constraints
#   ctu/<db>/declared-keys.csv   that database's declared primary and foreign
#                                keys, which score join discovery
#   gittables/sample/<topic>/<file>.parquet
#                                SAMPLE_SIZE tables drawn from a local GitTables
#                                copy at GITTABLES_DIR (one directory per topic)
#   gittables/sample/manifest.csv
#                                the drawn files, as topic,file
#   brewtrend/{formula,cask}/{formula,cask,30d,90d}.json
#                                Homebrew's catalogue and install analytics,
#                                the files arcform's brewtrend example loads.
#                                Homebrew publishes only the current day's, so
#                                each fetch replaces the last.
#   overture_places/place.parquet
#                                the places of central Montreal (OVERTURE_BBOX)
#                                from Overture Maps' current release, or from
#                                OVERTURE_RELEASE; about 8 MB. Overture keeps
#                                only its newest releases, so each fetch
#                                replaces the last.
#   github_archive/2025-06-08-3.json.gz
#                                one hour of GitHub's public events from GH
#                                Archive, as published (50 MB, about 360 MB
#                                unpacked)
#   edgar_company_facts/company.ndjson
#                                the SEC's company facts for the 50 companies
#                                in EDGAR_CIKS, each published file as one line
#                                (about 9 MB to fetch, 120 MB unpacked). Needs
#                                SEC_USER_AGENT, naming you and a contact
#                                address, as the SEC asks of automated
#                                requests. The SEC adds to the files as
#                                companies file, so each fetch replaces the
#                                last.
#   fhir_bulk/<Resource>.000.ndjson
#                                SMART on FHIR's smallest sample bulk export:
#                                synthetic patient records, one file per
#                                resource type, pinned to one commit (under
#                                1 MB to fetch, about 9 MB unpacked)
#   openfda_events/drug-event.json
#                                openFDA's drug adverse event reports, the
#                                first download file of OPENFDA_QUARTER whole:
#                                12,000 reports (20 MB, about 143 MB
#                                unpacked). openFDA exports every quarter
#                                again when it updates, so counts can move.
#
# A database, or the GitHub hour, already fetched is skipped; delete its
# directory to fetch it again. The GitTables sample is drawn again on every
# run, and replaces the last one.
#
# Tables are copied with mysql_query rather than through the attached
# catalogue, which confuses same-named tables across the server's databases.
#
# The sample is stratified by topic: files are ranked within their topic by the
# md5 of `<topic>/<file>` and the seed, then taken rank by rank across all
# topics, so each topic gives an equal share until it runs out. md5 of the
# relative path keeps the draw the same wherever the copy lives and under any
# DuckDB version.
#
# Needs the DuckDB 2.0 command-line tool on PATH (or named by DUCKDB), and the
# network for the CTU tier and the nested sets.
set -euo pipefail

CTU_DBS=(Chinook northwind sakila classicmodels pubs AdventureWorks2014 ErgastF1 lahman_2014
  Hockey Basketball_men financial imdb_small imdb_MovieLens Mondial GOSales Walmart_2014
  world university stats_CEB employee TubePricing CraftBeer Countries PremierLeague ccs)
CTU_CONN='host=relational.fel.cvut.cz port=3306 user=guest password=ctu-relational'
SAMPLE_SIZE=2000
SEED=20261026
OVERTURE_BBOX=(-73.65 45.45 -73.50 45.56) # west south east north

: "${DOVETAIL_CORPUS:?set DOVETAIL_CORPUS to the directory the corpus is written to}"
DUCKDB=${DUCKDB:-duckdb}

duck() { "$DUCKDB" -no-agent "$@"; }

# A single-quoted SQL string literal.
sql_str() { printf "'%s'" "${1//\'/\'\'}"; }

fetch_ctu() {
  local out=$DOVETAIL_CORPUS/ctu db part tables t sql attach inner
  mkdir -p "$out"
  for db in "${CTU_DBS[@]}"; do
    if [[ -f $out/$db/declared-keys.csv ]]; then echo "skip ctu/$db"; continue; fi
    echo "== ctu/$db"
    part=$out/.$db.part
    rm -rf "$part" && mkdir -p "$part"
    attach="INSTALL mysql; LOAD mysql; ATTACH $(sql_str "$CTU_CONN database=$db") AS src (TYPE mysql, READ_ONLY);"
    tables=$(duck -noheader -list -c "$attach
      SELECT table_name FROM mysql_query('src', 'SELECT table_name FROM information_schema.tables WHERE table_schema = ''$db'' AND table_type = ''BASE TABLE''') ORDER BY 1;")
    if [[ -z $tables ]]; then
      echo "ctu/$db: the server lists no base tables; check the name against CTU_DBS" >&2
      exit 1
    fi
    sql=$attach
    while IFS= read -r t; do
      [[ -n $t ]] || continue
      # The MySQL query is itself a string inside mysql_query's string argument.
      inner="SELECT * FROM \`$db\`.\`$t\`"
      sql+=" COPY (SELECT * FROM mysql_query('src', $(sql_str "$inner"))) TO $(sql_str "$part/$t.parquet") (FORMAT parquet);"
    done <<<"$tables"
    sql+=" COPY (SELECT k.table_name, k.column_name, k.ordinal_position, k.referenced_table_name, k.referenced_column_name,
        CASE WHEN k.constraint_name = 'PRIMARY' THEN 'primary_key' ELSE 'foreign_key' END AS kind, k.constraint_name
      FROM mysql_query('src', 'SELECT table_name, column_name, ordinal_position, referenced_table_name, referenced_column_name, constraint_name FROM information_schema.key_column_usage WHERE table_schema = ''$db''') k
      WHERE k.constraint_name = 'PRIMARY' OR k.referenced_table_name IS NOT NULL
      ORDER BY kind, table_name, constraint_name, ordinal_position)
      TO $(sql_str "$part/declared-keys.csv") (HEADER);"
    duck -c "$sql" >/dev/null
    rm -rf "${out:?}/$db"
    mv "$part" "$out/$db"
  done
}

fetch_gittables() {
  : "${GITTABLES_DIR:?set GITTABLES_DIR to a local GitTables copy, one directory per topic}"
  local out=$DOVETAIL_CORPUS/gittables/sample topic file
  rm -rf "$out" && mkdir -p "$out"
  duck -c "
    COPY (
      WITH files AS (
        SELECT regexp_extract(file, '([^/]+)/[^/]+$', 1) AS topic, parse_filename(file) AS file
        FROM glob($(sql_str "$GITTABLES_DIR/*/*.parquet"))),
      ranked AS (
        SELECT topic, file, md5(topic || '/' || file || '$SEED') AS h,
          row_number() OVER (PARTITION BY topic ORDER BY md5(topic || '/' || file || '$SEED')) AS r
        FROM files),
      drawn AS (SELECT topic, file FROM ranked ORDER BY r, h LIMIT $SAMPLE_SIZE)
      SELECT * FROM drawn ORDER BY topic, file)
    TO $(sql_str "$out/manifest.csv") (HEADER);" >/dev/null
  # Each row is topic,file, with DuckDB's CSV quoting where a name needs it.
  duck -noheader -list -separator $'\t' -c "SELECT topic, file FROM read_csv($(sql_str "$out/manifest.csv"), all_varchar = true)" |
    while IFS=$'\t' read -r topic file; do
      mkdir -p "$out/$topic"
      cp "$GITTABLES_DIR/$topic/$file" "$out/$topic/$file"
    done
  echo "gittables/sample: $(($(wc -l <"$out/manifest.csv") - 1)) tables"
}

fetch_brewtrend() {
  local out=$DOVETAIL_CORPUS/brewtrend api=https://formulae.brew.sh/api kind
  mkdir -p "$out/formula" "$out/cask"
  curl -fsSL -o "$out/formula/formula.json" "$api/formula.json"
  curl -fsSL -o "$out/cask/cask.json" "$api/cask.json"
  for kind in 30d 90d; do
    curl -fsSL -o "$out/formula/$kind.json" "$api/analytics/install-on-request/homebrew-core/$kind.json"
    curl -fsSL -o "$out/cask/$kind.json" "$api/analytics/cask-install/homebrew-cask/$kind.json"
  done
  echo "brewtrend: fetched $(date -u +%Y-%m-%d)"
}

fetch_overture_places() {
  local out=$DOVETAIL_CORPUS/overture_places release=${OVERTURE_RELEASE:-} west south east north
  if [[ -z $release ]]; then
    release=$(curl -fsSL https://stac.overturemaps.org/catalog.json |
      sed -nE 's/.*"latest": ?"([0-9.-]+)".*/\1/p')
  fi
  if [[ -z $release ]]; then
    echo "overture_places: Overture's catalogue names no latest release; set OVERTURE_RELEASE" >&2
    exit 1
  fi
  read -r west south east north <<<"${OVERTURE_BBOX[*]}"
  mkdir -p "$out"
  # The bbox filter reads only the row groups that cover the region.
  duck -c "
    INSTALL httpfs; LOAD httpfs;
    CREATE SECRET (TYPE s3, PROVIDER config, REGION 'us-west-2');
    COPY (
      SELECT * FROM read_parquet(
        $(sql_str "s3://overturemaps-us-west-2/release/$release/theme=places/type=place/*"),
        hive_partitioning = false)
      WHERE bbox.xmin BETWEEN $west AND $east AND bbox.ymin BETWEEN $south AND $north
      ORDER BY id)
    TO $(sql_str "$out/place.parquet.part") (FORMAT parquet, COMPRESSION zstd);" >/dev/null
  mv "$out/place.parquet.part" "$out/place.parquet"
  echo "overture_places: fetched release $release"
}

# A quiet Sunday hour, whole. Later hours can lack commit lists, or pushes
# altogether, which the answer key needs.
GITHUB_ARCHIVE_HOUR=2025-06-08-3

fetch_github_archive() {
  local out=$DOVETAIL_CORPUS/github_archive file=$GITHUB_ARCHIVE_HOUR.json.gz
  if [[ -f $out/$file ]]; then echo "skip github_archive/$file"; return; fi
  mkdir -p "$out"
  curl -fsSL -o "$out/$file.part" "https://data.gharchive.org/$file"
  mv "$out/$file.part" "$out/$file"
  echo "github_archive: fetched $file"
}

# Companies drawn from the SEC's company_tickers.json, which lists them by size:
# 40 ranks spread evenly on a log scale and 20 spread evenly, less the overlaps
# and those with no facts file. One has a file with no facts in it.
EDGAR_CIKS=(
  6281 6951 59478 67088 78003 80424 101829 103730 315213 320193
  354950 723125 789019 854775 898173 933034 937966 1018724 1018963 1045810
  1051003 1056696 1060822 1076378 1145197 1318605 1372612 1403161 1466258 1514860
  1546296 1645460 1652044 1680367 1694028 1721484 1730168 1737806 1783180 1837493
  1856031 1861107 1919246 1944552 1973832 2020919 2023554 2052568 2073515 2074176
)

fetch_edgar_company_facts() {
  : "${SEC_USER_AGENT:?set SEC_USER_AGENT to a name and contact address, which the SEC asks of automated requests}"
  local out=$DOVETAIL_CORPUS/edgar_company_facts cik
  mkdir -p "$out"
  : >"$out/company.ndjson.part"
  for cik in "${EDGAR_CIKS[@]}"; do
    curl -fsSL --compressed -A "$SEC_USER_AGENT" \
      "https://data.sec.gov/api/xbrl/companyfacts/CIK$(printf '%010d' "$cik").json" >>"$out/company.ndjson.part"
    echo >>"$out/company.ndjson.part"
    sleep 0.15 # the SEC allows 10 requests a second
  done
  mv "$out/company.ndjson.part" "$out/company.ndjson"
  echo "edgar_company_facts: fetched ${#EDGAR_CIKS[@]} companies $(date -u +%Y-%m-%d)"
}

# The head of the repository's 10-patients branch, whole: nothing is sampled
# from it.
FHIR_BULK_COMMIT=54fa822575407ffc3255bc1d510749a28c29eb38

fetch_fhir_bulk() {
  local out=$DOVETAIL_CORPUS/fhir_bulk part=$DOVETAIL_CORPUS/.fhir_bulk.part
  rm -rf "$part" && mkdir -p "$part/files"
  curl -fsSL -o "$part/export.tar.gz" \
    "https://github.com/smart-on-fhir/sample-bulk-fhir-datasets/archive/$FHIR_BULK_COMMIT.tar.gz"
  tar -xzf "$part/export.tar.gz" -C "$part/files" --strip-components=1
  rm -rf "$out"
  mv "$part/files" "$out"
  rm -rf "$part"
  echo "fhir_bulk: $(find "$out" -name '*.000.ndjson' | wc -l | tr -d ' ') resource files"
}

OPENFDA_QUARTER=2024q1

fetch_openfda_events() {
  local out=$DOVETAIL_CORPUS/openfda_events index url
  # A quarter's number of parts, which each file's name holds, can change with
  # an export, so the name comes from openFDA's index.
  index=$(curl -fsSL https://api.fda.gov/download.json)
  url=$(grep -oE "https://[^\"]*/drug/event/$OPENFDA_QUARTER/drug-event-0001-of-[0-9]+\.json\.zip" <<<"$index") || true
  if [[ -z $url ]]; then
    echo "openfda_events: openFDA's index lists no first file for $OPENFDA_QUARTER" >&2
    exit 1
  fi
  mkdir -p "$out"
  curl -fsSL -o "$out/drug-event.zip.part" "$url"
  unzip -p "$out/drug-event.zip.part" >"$out/drug-event.json.part"
  mv "$out/drug-event.json.part" "$out/drug-event.json"
  rm "$out/drug-event.zip.part"
  echo "openfda_events: fetched ${url##*/event/}"
}

tiers=("$@")
[[ ${#tiers[@]} -gt 0 ]] || tiers=(ctu gittables)
for tier in "${tiers[@]}"; do
  case $tier in
    ctu) fetch_ctu ;;
    gittables) fetch_gittables ;;
    brewtrend) fetch_brewtrend ;;
    overture_places) fetch_overture_places ;;
    github_archive) fetch_github_archive ;;
    edgar_company_facts) fetch_edgar_company_facts ;;
    fhir_bulk) fetch_fhir_bulk ;;
    openfda_events) fetch_openfda_events ;;
    *) echo "unknown tier: $tier (expected ctu, gittables, brewtrend, overture_places, github_archive, edgar_company_facts, fhir_bulk or openfda_events)" >&2; exit 2 ;;
  esac
done
