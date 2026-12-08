# Security residuals — reviewed-scope recheck

**Status:** exact-scope security recheck **PASS**; **not** a full-system security approval.
**Candidate:** `a563bae` (cherry-picked into `feat/sqlite-journal` as `eb7c5f7`).
**Basis:** second independent security recheck. Integration is closed; no further merges are in
scope for this record.
**Scope of this file:** documentation only. It records the reviewed scope and the nonblocking
residuals below. It changes **no** security code, schema, configuration, harness, or deployment.
**Data:** no production data was used for this review.

## Reviewed scope — PASS

The recheck covered the exact `a563bae` diff and its integration into `feat/sqlite-journal`
(`eb7c5f7`). Within that scope the review returned **PASS**. Every residual below is explicitly
**nonblocking** for the reviewed scope; none reopens that verdict. This PASS is limited to the
reviewed diff and does not certify the wider system, deployment, or legacy compatibility surface.

## Nonblocking residuals

1. **Inventory exporter output cap vs parser input cap.** The canonical serializer can emit output
   larger than the 16 MiB parser input cap. The exporter therefore has a reachable output/parser
   ceiling mismatch. Behaviour is **fail-closed** (the oversized output is rejected, not truncated
   into something silently accepted), so this is not a security bypass.
2. **List projection `last_message_id` is not auditable.** The list projection exposes a value the
   audit path does not reconstruct or verify, so it cannot be independently reconciled from audit
   data alone.
3. **`dm_lookup` unsorted pair.** Audit is clean, but runtime uses an unordered pair key, leaving a
   **runtime mapping missing** case. Any such gap is treated as manual data remediation, not an
   automatic security fault.
4. **Cursor timestamp consistency unvalidated.** Cursor ordering does not validate that the carried
   timestamp matches the referenced row. Only the **foreign ID is withheld**; timestamp coherence is
   not otherwise enforced.
5. **CasLWT timeout reporting.** A CAS/LWT timeout surfaces as **HTTP 500** rather than a distinct
   retryable/public outcome. Clients cannot distinguish a contention timeout from an internal error
   from the response alone.
6. **Old TSV inventory rejected.** Legacy TSV inventories are rejected, and the accepted format
   version remains **1** unchanged. No compatibility shim was added in this scope.
7. **Nullable `read_state.through_message_id`.** The column is nullable. Exporters **must** skip
   rows with a missing `through_message_id`; the skip is an exporter requirement, not enforced by
   the schema.
8. **`fetch_read_cursors` LIMIT 10 without ORDER BY.** The query caps at 10 rows and specifies no
   deterministic ordering, so which 10 are returned is availability-dependent.
9. **Legacy frozen `last_message` timestamp 0.** Legacy frozen rows carry `timestamp = 0` and rely
   on compatibility sorting; ordering is correct only as long as that sort path is preserved.
10. **Partial independent rerun of ignored tests.** Only **10 of 49** ignored tests were rerun
    independently. The author's 49-test run and the 72 unit tests pass, but full independent
    coverage of the ignored set was not re-established in this recheck.

## Deployment preconditions

These are operating conditions, not code guarantees. Violating them can convert a residual into a
live correctness or data-integrity problem.

- **All old readers and writers must be quiesced** before the new mapping path is trusted.
- **Single datacenter only:** `LocalSerial`/`LocalQuorum` consistency. No cross-DC assumption is
  supported by this review.
- **No concurrent operator mapping writes.** A legacy plain upsert can **overwrite** a new mapping,
  so operator writes must be serialized against the new path.

## Additional observations

- **Random legacy parallel thread:** a legacy parallel path remains reachable at random and is not
  covered by this review as an exclusive path.
- **Zero-member group:** there is **no self-heal** for a zero-member group; recovery is manual.
- **Nonlegacy shared ID content:** content is protected by the row/cursor/list/peer checks, but
  **exclusivity is enforced only by the inventory** path. There is no second independent exclusivity
  guard.

## Non-approval statement

This record documents a **reviewed-scope PASS** plus the nonblocking residuals above. It is **not**
a full-system approval, not a production sign-off, and not a claim that the residuals are harmless
in every deployment. No code was modified to produce this file.
