# Plan: merge all open PRs in dependency order

Date: 2026-12-09. Scope: all 18 open PRs.

## 1. Dependency graph (base refs establish merge order)

Two stacks plus two main-based PRs that already contain the calamine branch.

### Stack W — wayfinder (base main / feat/**)

```
196 feat/wayfinder-dossier-resume        base main                     GREEN
 └─ 197 jamon8888/wayfinder-190-progress base feat/wayfinder-dossier-resume  GREEN
     ├─ 198 jamon8888/wayfinder-143-egress     base 197
     ├─ 199 jamon8888/wayfinder-190-tests      base 197
     └─ 200 feat/wayfinder-151-viewer-progress base 197
```

### Stack H — hacienda / calamine (base main → fix/calamine-advisory)

```
206 fix/calamine-advisory                    base main           26 checks PENDING
 ├─ 208 jamon8888/wayfinder-145-catalog      base 206
 │   └─ 212 jamon8888/wayfinder-17-local-retrieval  base 208   DRAFT
 ├─ 209 codex/ps1-protected-documents-main   base 206
 │   └─ 219 codex/ps1-protected-offsets-followup base 209
 ├─ 210 jamon8888/hacienda-203-investigation base 206
 ├─ 211 fix/issue-189-ocr-corpus             base 206            DRAFT
 ├─ 213 fix/claude-messages-output-config    base 206
 ├─ 214 jamon8888/wayfinder-154-key-rotation base 206
 └─ 218 fix/tesseract-neon-link-fix          base 206
```

### Main-based, already contain #206's content

```
216 jamon8888/hacienda-155-egress  base main  (merges fix/calamine-advisory)
217 jamon8888/hacienda-156-audit   base main  (merges fix/calamine-advisory) — fixed d048feb
```

## 2. Merge order (waves)

| Wave | PRs | Gate |
|---|---|---|
| 0 | unblock CI | Actions must unstick (see §4) |
| 1 | 196, then 197 | both already green |
| 2 | 198, 199, 200 | need CI to exist — see §4 |
| 3 | **206** | critical path; 8 branches depend on it. Needs NEON fix verified |
| 4 | 208, 209, 210, 213, 214 | rebase onto #206 post-merge |
| 5 | 211 (draft→ready), 212 (draft→ready), 218, 219 | 212 after 208; 219 after 209 |
| 6 | 216, 217 | after 206 merges, refresh onto main (they merge 206's content, so rebase to avoid duplication) |

## 3. Known-correct / known-broken per PR

- **Green and verifiable:** 196 (26 checks, all 4 desktop legs SUCCESS), 197.
- **Pending, unverifiable:** 206, 216 (Actions stalled; 26 checks queued, 0 completed).
- **Red, now fixed and pushed:** 217 (`d048feb`) — was red on Lint (duplicate `exporte` key) + macos-universal + windows-arm64 (tesseract NEON).
- **Never had CI run:** 198, 199, 200, 212, 219, 209 — their base branch is neither `main` nor `feat/**`, so the `pull_request` trigger never fires. Merging these is currently green-by-absence.
- **Drafts:** 211, 212 — must be marked ready and CI-verified before merge.

## 4. Blockers that must be cleared before any merge

1. **GitHub Actions is stalled.** Runs created 12:23Z are still `queued` 80+ minutes later, across every workflow on the repo. Nothing pushed now can be verified. Do not merge 206/216/217 until their checks actually execute.
2. **CI trigger gap.** PRs based on non-`main`/non-`feat/**` branches never get CI:
   198, 199, 200, 212 (base wayfinder-150/190 chains), 209, 219 (base codex chains).
   Fix by either:
   - broadening `on.pull_request.branches` to include those patterns, **or**
   - restacking each PR onto main as the chain merges.
   Without one of these, several PRs merge with zero automated verification.
3. **Tesseract NEON defect** (affects every branch carrying the xberg `30ea0f7b` bump: 206, 216, 217, and all of stack H).
   Fix shipped on 206 (`db54bd2`) and 216 (`de41e36c`) and merged into 217:
   - `NEON_COMPILE_FLAGS /D__ARM_NEON` via tesseract's per-source hook (`set_source_files_properties`).
   - `CMAKE_SYSTEM_NAME Darwin` on the macOS x86_64 slice so the arm64 host does not clobber the declared processor.
   Note the defect is **not** caused by the xberg bump alone — the macOS half is a host-vs-target arch mismatch that exists independently.
4. **Drafts** 211 and 212 need content review + `gh pr ready` before they are merge candidates.

## 5. Recommended next actions (in order)

1. Restack / re-run to escape the Actions queue — do not merge blind.
2. Merge 196 → 197 (safe, already green).
3. Verify 206's NEON fix on a real Windows ARM64 + macOS universal run; when green, merge 206.
4. Rebase 208, 209, 210, 211, 213, 214, 218 onto the merged 206; verify each; merge.
5. Merge 208 → 212; merge 209 → 219.
6. Rebase 216 and 217 onto the merged 206 (they duplicate its content) and merge.
7. Decide on the CI-trigger gap for 198/199/200 before merging them.

## 6. Residual risk

- Three of my own CI attempts in this area failed for the same reason each time (a macro/flag that never reached the compiler). The current fix is the first one verified against tesseract's own hook in local CMake tests, but the MSVC ARM64 compile itself is still unverified until CI runs.
- Merging any of 198/199/200/212/219/209 while CI does not run for them means shipping without a build/test gate.