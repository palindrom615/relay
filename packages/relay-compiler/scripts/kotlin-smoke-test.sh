#!/usr/bin/env bash
# End-to-end Kotlin codegen + kotlinc + jetpack-compose-relay JVM runtime smoke test.
#
# Usage:
#   packages/relay-compiler/scripts/kotlin-smoke-test.sh [RELAY_BIN] [RELAY_RUNTIME_JAR]
#
# Environment overrides:
#   RELAY_BIN          path to compiled fork relay binary (default: compiler/target/debug/relay)
#   RELAY_RUNTIME_JAR  path to relay-runtime-jvm-*.jar
#   GRADLE_CACHE_DIR   Gradle module cache containing kotlin-compiler-embeddable + runtime deps (default: ~/.gradle/caches/modules-2/files-2.1)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
RELAY_BIN="${1:-${RELAY_BIN:-$REPO_ROOT/compiler/target/debug/relay}}"
RUNTIME_JAR="${2:-${RELAY_RUNTIME_JAR:-$REPO_ROOT/../jetpack-compose-relay/relay-runtime/build/libs/relay-runtime-jvm-0.3.0.jar}}"
GRADLE_CACHE="${GRADLE_CACHE_DIR:-$HOME/.gradle/caches/modules-2/files-2.1}"

if [ ! -x "$RELAY_BIN" ]; then
  echo "ERROR: relay binary not found or not executable: $RELAY_BIN" >&2
  exit 1
fi
if [ ! -f "$RUNTIME_JAR" ]; then
  echo "ERROR: relay-runtime JVM jar not found: $RUNTIME_JAR" >&2
  exit 1
fi

KOTLINC_JAR="$(find "$GRADLE_CACHE/org.jetbrains.kotlin/kotlin-compiler-embeddable" -name 'kotlin-compiler-embeddable-*.jar' | sort -V | tail -n 1)"
KOTLIN_VER="$(basename "$KOTLINC_JAR" | sed -E 's/^kotlin-compiler-embeddable-(.*)\.jar$/\1/')"
STDLIB_JAR="$(find "$GRADLE_CACHE/org.jetbrains.kotlin/kotlin-stdlib/$KOTLIN_VER" -name "kotlin-stdlib-$KOTLIN_VER.jar" | head -n 1)"
SCRIPT_JAR="$(find "$GRADLE_CACHE/org.jetbrains.kotlin/kotlin-script-runtime/$KOTLIN_VER" -name "kotlin-script-runtime-$KOTLIN_VER.jar" | head -n 1)"
ANNOTATIONS_JAR="$(find "$GRADLE_CACHE/org.jetbrains/annotations" -name 'annotations-*.jar' | sort -V | tail -n 1)"
COROUTINES_JAR="$(find "$GRADLE_CACHE/org.jetbrains.kotlinx/kotlinx-coroutines-core-jvm" -name 'kotlinx-coroutines-core-jvm-*.jar' | sort -V | tail -n 1)"
SER_CORE_JAR="$(find "$GRADLE_CACHE/org.jetbrains.kotlinx/kotlinx-serialization-core-jvm" -name 'kotlinx-serialization-core-jvm-*.jar' | sort -V | tail -n 1)"
SER_JSON_JAR="$(find "$GRADLE_CACHE/org.jetbrains.kotlinx/kotlinx-serialization-json-jvm" -name 'kotlinx-serialization-json-jvm-*.jar' | sort -V | tail -n 1)"

WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/relay-kotlin-smoke.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

mkdir -p "$WORKDIR/src" "$WORKDIR/__generated__"

cat > "$WORKDIR/schema.graphql" <<'EOF'
scalar DateTime

interface Node {
  id: ID!
}

type User implements Node {
  id: ID!
  name: String!
}

type Query {
  node(id: ID!): Node
  viewer: User
}
EOF

cat > "$WORKDIR/clientSchema.graphql" <<'EOF'
enum ReviewStatus {
  ACTIVE
  ARCHIVED
}

interface HasTitle {
  requiredTitle: String!
}

type ReviewAddress {
  city: String
  zipCode: String
}

interface ReviewCard {
  title: String
}

type ReviewPhotoCard implements ReviewCard {
  title: String
  imageUrl: String
  secretToken: String
}

type ReviewSummary {
  headline: String
  unusedBody: String
  status: ReviewStatus
  requiredTag: String!
  address: ReviewAddress
  card: ReviewCard
}

extend type User {
  isSelected: Boolean
  reviewSummary: ReviewSummary @relay_resolver(fragment_name: "SmokeUserGreeting_user", import_path: "./src/SmokeResolvers.js", has_output_type: true)
  feedItem: FeedCard @relay_resolver(fragment_name: "SmokeUserGreeting_user", import_path: "./src/SmokeResolvers.js")
  conflictItem: ConflictBase @relay_resolver(fragment_name: "SmokeUserGreeting_user", import_path: "./src/SmokeResolvers.js")
}

interface ConflictBase {
  kind: String
}

union FeedCard = TextCard | PhotoCard
EOF

cat > "$WORKDIR/src/SmokeResolvers.js" <<'EOF'
'use strict';
const graphql = (strings) => strings;

/**
 * @relayField User.greeting(prefix: String): String
 * @rootFragment SmokeUserGreeting_user
 */
function greeting(user, args) { return null; }

/**
 * @relayField User.bestFriend: User
 * @rootFragment SmokeBestFriend_user
 */
function bestFriend(user) { return null; }

/**
 * @relayType LocalProfile
 * @weak
 */
/**
 * @relayField LocalProfile.displayName: String
 */
function displayName(model) { return null; }
/**
 * @relayField LocalProfile.score: Int
 */
function score(model) { return null; }
/**
 * @relayField LocalProfile.status: ReviewStatus
 */
function status(model) { return null; }
/**
 * @relayField LocalProfile.statuses: [ReviewStatus!]
 */
function statuses(model) { return null; }
/**
 * @relayField LocalProfile.updatedAt: DateTime
 */
function updatedAt(model) { return null; }
/**
 * @relayField LocalProfile.secretNote: String
 */
function secretNote(model) { return null; }

/**
 * @relayField User.profile: LocalProfile
 * @rootFragment SmokeUserProfile_user
 */
function profile(user) { return null; }

/**
 * @relayType SavedFilter
 */
function SavedFilter(id) { return null; }
/**
 * @relayField SavedFilter.label: String
 */
function label(model) { return null; }
/**
 * @relayField SavedFilter.internalTag: String
 */
function internalTag(model) { return null; }
/**
 * @relayField Query.savedFilter: SavedFilter
 */
function savedFilter() { return null; }

/**
 * @relayType TextCard
 * @weak
 */
/**
 * @relayField TextCard.body: String
 */
function body(model) { return null; }
/**
 * @relayField TextCard.internalText: String
 */
function internalText(model) { return null; }

/**
 * @relayType PhotoCard
 * @weak
 */
/**
 * @relayField PhotoCard.url: String
 */
function url(model) { return null; }
/**
 * @relayField PhotoCard.secretUrl: String
 */
function secretUrl(model) { return null; }

/**
 * @relayType IntCard implements ConflictBase
 * @weak
 */
/**
 * @relayField IntCard.kind: String
 */
function intKind(model) { return null; }
/**
 * @relayField IntCard.payload: Int
 */
function intPayload(model) { return null; }
/**
 * @relayField IntCard.computed(req: String!): String
 */
function computed(model, args) { return null; }

/**
 * @relayType StrCard implements ConflictBase
 * @weak
 */
/**
 * @relayField StrCard.kind: String
 */
function strKind(model) { return null; }
/**
 * @relayField StrCard.payload: String
 */
function strPayload(model) { return null; }

graphql`
fragment SmokeUserGreeting_user on User {
  name
}

fragment SmokeBestFriend_user on User {
  id
}

fragment SmokeUserProfile_user on User {
  name
}

fragment LeafScore on LocalProfile {
  score
}

fragment BranchA on LocalProfile {
  ...LeafScore
}

fragment BranchB on LocalProfile {
  ...LeafScore
}

fragment User__id on User {
  myGreeting: greeting(prefix: "Hi")
  isSelected
}

query SmokeRuntimeQuery {
  viewer {
    ...User__id
    bestFriend @waterfall {
      id
      name
    }
    profile {
      myName: displayName
      status
      statuses
      updatedAt
      ...BranchA
      ...BranchB
    }
  }
  savedFilter {
    label
  }
}

query SmokeAllQuery($showCond: Boolean!) {
  viewer {
    reviewSummary {
      headline
      status
      requiredTag @include(if: $showCond)
      address {
        city
      }
      card {
        title
        ... on ReviewPhotoCard {
          imageUrl
        }
      }
    }
    feedItem {
      ... on TextCard {
        body
      }
      ... on PhotoCard {
        url
      }
    }
    conflictItem {
      ... on IntCard {
        payload
        computed(req: "abc")
      }
      ... on StrCard {
        payload
      }
    }
  }
}
`;
EOF

cat > "$WORKDIR/relay.config.json" <<'EOF'
{
  "src": "./src",
  "schema": "./schema.graphql",
  "schemaExtensions": ["./clientSchema.graphql"],
  "artifactDirectory": "./__generated__",
  "language": "kotlin",
  "kotlinPackage": "io.github.palindrom615.relay.smoke.generated",
  "customScalarTypes": {
    "DateTime": "kotlin.String"
  },
  "featureFlags": {
    "allow_output_type_resolvers": { "kind": "enabled" },
    "relay_resolver_enable_interface_output_type": { "kind": "enabled" }
  }
}
EOF

echo "[1/3] Running fork relay compiler..."
(cd "$WORKDIR" && "$RELAY_BIN" relay.config.json)

# Verify unselected secret fields are NOT exposed in generated query artifacts
for secret in secretNote internalTag unusedBody zipCode secretToken internalText secretUrl; do
  if grep -q "$secret" "$WORKDIR/__generated__/SmokeAllQuery.graphql.kt" "$WORKDIR/__generated__/SmokeRuntimeQuery.graphql.kt"; then
    echo "ERROR: unselected secret field '$secret' leaked into generated Kotlin!" >&2
    exit 1
  fi
done

cat > "$WORKDIR/SmokeMain.kt" <<'EOF'
package io.github.palindrom615.relay.smoke

import io.github.palindrom615.relay.runtime.store.ROOT_ID
import io.github.palindrom615.relay.runtime.store.RelayResolverRegistry
import io.github.palindrom615.relay.runtime.store.RelayStore
import io.github.palindrom615.relay.runtime.store.SingularReaderSelector
import io.github.palindrom615.relay.smoke.generated.*

fun main() {
    RelayPossibleTypes.register()

    // 1. $normalization split operation compiles & parses cleanly
    val splitOp = User__reviewSummary_NormalizationOperation.operation
    check(splitOp.name == "User__reviewSummary\$normalization")

    // 2. Enum roundtrip + UNKNOWN__ omission + null omission in toMap()
    val p1 = SmokeRuntimeQuery_LocalProfile_ResolverData(
        displayName = "Alice",
        score = 10,
        status = ReviewStatus.ACTIVE,
        statuses = listOf(ReviewStatus.ACTIVE, ReviewStatus.UNKNOWN__),
        updatedAt = "2026-12-21T00:00:00Z",
    )
    val p1Map = p1.toMap()
    check(p1Map["status"] == "ACTIVE") { "Expected wire string ACTIVE, got ${p1Map["status"]}" }
    check(p1Map["statuses"] == listOf("ACTIVE")) { "Non-null enum list must drop UNKNOWN__ instead of putting null: ${p1Map["statuses"]}" }
    check(SmokeRuntimeQuery_LocalProfile_ResolverData.fromMap(p1Map).statuses == listOf(ReviewStatus.ACTIVE))

    val pNullable = SmokeRuntimeQuery_LocalProfile_ResolverData(displayName = null, status = ReviewStatus.UNKNOWN__)
    val pNullableMap = pNullable.toMap()
    check(!pNullableMap.containsKey("displayName")) { "toMap must omit null optional fields: $pNullableMap" }
    check(!pNullableMap.containsKey("status")) { "toMap must omit UNKNOWN__ enum sentinel: $pNullableMap" }
    check(SmokeRuntimeQuery_LocalProfile_ResolverData.fromMap(mapOf("status" to "FUTURE_VAL")).status == ReviewStatus.UNKNOWN__)

    // 3. Conditional non-null (`ReviewSummary.requiredTag: String! @include`) omitted does not throw
    val emptySummary = SmokeAllQuery_ReviewSummary_ResolverData.fromMap(emptyMap())
    check(emptySummary.requiredTag == null)

    // 4. Custom scalar ScalarCodec error guidance on wrong runtime type
    val scalarErr = runCatching {
        SmokeRuntimeQuery_LocalProfile_ResolverData.fromMap(mapOf("updatedAt" to 12345))
    }.exceptionOrNull()
    check(scalarErr != null && scalarErr.message?.contains("ScalarCodec") == true) {
        "Expected ScalarCodec error, got: $scalarErr"
    }

    // 5. Union concrete fields preserved & roundtrip
    val feedCard = SmokeAllQuery_FeedCard_ResolverData(__typename = "PhotoCard", url = "https://img/1.png")
    check(SmokeAllQuery_FeedCard_ResolverData.fromMap(feedCard.toMap()) == feedCard)

    // 6. Concrete field type conflict widens to Any? (preserves both Int and String)
    val cInt = SmokeAllQuery_ConflictBase_ResolverData(__typename = "IntCard", payload = 42)
    val cStr = SmokeAllQuery_ConflictBase_ResolverData(__typename = "StrCard", payload = "hello")
    check(SmokeAllQuery_ConflictBase_ResolverData.fromMap(cInt.toMap()).payload == 42)
    check(SmokeAllQuery_ConflictBase_ResolverData.fromMap(cStr.toMap()).payload == "hello")

    // 7. Nested object & interface concrete fields
    val addr = SmokeAllQuery_ReviewAddress_ResolverData(city = "Seoul")
    val card = SmokeAllQuery_ReviewCard_ResolverData(__typename = "ReviewPhotoCard", title = "T", imageUrl = "https://img/2.png")
    val summary = SmokeAllQuery_ReviewSummary_ResolverData(
        headline = "Head",
        status = ReviewStatus.ARCHIVED,
        address = addr,
        card = card,
    )
    check(SmokeAllQuery_ReviewSummary_ResolverData.fromMap(summary.toMap()) == summary)

    // 8. End-to-end RelayStore execution via ONLY generated register* helpers (ZERO manual registry.register!)
    val registry = RelayResolverRegistry()
    // User__id fragment NOT skipped + alias + args
    User__id.registerGreetingResolver(registry) { dep, args ->
        val prefix = args["prefix"] as? String ?: "Hello"
        dep?.name?.let { "$prefix, $it!" }
    }
    SmokeRuntimeQuery.registerBestFriendResolver(registry) { dep, _ ->
        dep?.id?.let { SmokeRuntimeQuery_User_ResolverData(id = "u2") }
    }
    SmokeRuntimeQuery.registerProfileResolver(registry) { dep, _ ->
        dep?.name?.let { p1 }
    }
    SmokeRuntimeQuery.registerDisplayNameResolver(registry) { dep, _ -> dep?.displayName }
    SmokeRuntimeQuery.registerScoreResolver(registry) { dep, _ -> dep?.score }
    SmokeRuntimeQuery.registerStatusResolver(registry) { dep, _ -> dep?.status }
    SmokeRuntimeQuery.registerStatusesResolver(registry) { dep, _ -> dep?.statuses }
    SmokeRuntimeQuery.registerUpdatedAtResolver(registry) { dep, _ -> dep?.updatedAt }
    SmokeRuntimeQuery.registerSavedFilterResolver(registry) { _, _ -> SmokeRuntimeQuery_SavedFilter_ResolverData(id = "f1") }
    SmokeRuntimeQuery.registerSavedFilterModelResolver(registry) { id ->
        SmokeRuntimeQuery_SavedFilter_ResolverData(id = id, label = "Filter-$id")
    }
    SmokeRuntimeQuery.registerLabelResolver(registry) { dep, _ -> dep?.label }
    SmokeAllQuery.registerComputedResolver(registry) { _, args -> "computed:${args["req"]}" }

    val store = RelayStore(relayResolvers = registry)
    store.commitUpdate { proxy ->
        val u1 = proxy.create("u1", "User")
        u1.setValue("u1", "id")
        u1.setValue("Alice", "name")
        u1.setValue(true, "isSelected")

        val u2 = proxy.create("u2", "User")
        u2.setValue("u2", "id")
        u2.setValue("Bob", "name")

        proxy.getRoot().setLinkedRecord(u1, "viewer")
    }

    // Verify alias + args + client extension through User__id fragment
    val userIdSnap = store.lookup(SingularReaderSelector("u1", User__id.fragment, emptyMap()))
    val userIdData = User__id.parseData(userIdSnap.data!!)
    check(userIdData.myGreeting == "Hi, Alice!") { "Unexpected aliased+arg greeting: ${userIdData.myGreeting}" }
    check(userIdData.isSelected == true)

    // Verify full SmokeRuntimeQuery end-to-end (weak profile enum wire -> ReviewStatus.ACTIVE, diamond spread score, alias myName, custom scalar updatedAt, strong savedFilter, server bestFriend)
    val querySnap = store.lookup(SingularReaderSelector(ROOT_ID, SmokeRuntimeQuery.request.fragment, emptyMap()))
    val queryData = SmokeRuntimeQuery.parseData(querySnap.data!!)
    val viewer = queryData.viewer ?: error("viewer null")
    check(viewer.bestFriend?.name == "Bob") { "Unexpected bestFriend: ${viewer.bestFriend}" }
    val prof = viewer.profile ?: error("profile null")
    check(prof.myName == "Alice") { "Unexpected aliased displayName: ${prof.myName}" }
    check(prof.status == ReviewStatus.ACTIVE) { "Expected ReviewStatus.ACTIVE after wire conversion, got: ${prof.status}" }
    check(prof.statuses == listOf(ReviewStatus.ACTIVE)) { "Expected non-null enum list [ACTIVE] without UNKNOWN__/null, got: ${prof.statuses}" }
    check(prof.updatedAt == "2026-12-21T00:00:00Z") { "Unexpected custom scalar: ${prof.updatedAt}" }
    check(queryData.savedFilter?.label == "Filter-f1") { "Unexpected savedFilter: ${queryData.savedFilter}" }
    // Verify diamond-spread fragment `LeafScore` reads score = 10 from weak profile record
    val scoreSnap = store.lookup(SingularReaderSelector(prof.__id, LeafScore.fragment, emptyMap()))
    val scoreData = LeafScore.parseData(scoreSnap.data!!)
    check(scoreData.score == 10) { "Unexpected diamond spread score: ${scoreData.score}" }

    val computedFn = registry.resolve("IntCard", "computed", null)!!
    check(computedFn.invoke(null, mapOf("req" to "abc")) == "computed:abc")

    println("KOTLIN_SMOKE_ALL_OK: splitOp=${splitOp.name}, myGreeting=${userIdData.myGreeting}, status=${prof.status}, score=${scoreData.score}, bestFriend=${viewer.bestFriend.name}, savedFilter=${queryData.savedFilter.label}, unionUrl=${feedCard.url}, conflictInt=${cInt.payload}, conflictStr=${cStr.payload}")
}
EOF

echo "[2/3] Compiling generated .graphql.kt + SmokeMain.kt with K2JVMCompiler ($KOTLIN_VER)..."
COMPILER_CP="$KOTLINC_JAR:$STDLIB_JAR:$SCRIPT_JAR:$COROUTINES_JAR:$ANNOTATIONS_JAR"
CP="$RUNTIME_JAR:$STDLIB_JAR:$COROUTINES_JAR:$SER_CORE_JAR:$SER_JSON_JAR:$ANNOTATIONS_JAR"
java -cp "$COMPILER_CP" org.jetbrains.kotlin.cli.jvm.K2JVMCompiler \
  -no-stdlib \
  -Werror \
  -cp "$CP" \
  -d "$WORKDIR/smoke.jar" \
  "$WORKDIR/__generated__"/*.kt "$WORKDIR/SmokeMain.kt"

echo "[3/3] Running JVM runtime smoke assertions..."
java -cp "$WORKDIR/smoke.jar:$CP" io.github.palindrom615.relay.smoke.SmokeMainKt
