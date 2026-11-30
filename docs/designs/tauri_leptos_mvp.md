# Adzuki Architecture Transition: Tauri v2 + Leptos & Sans-IO Functional Core

* **Author:** Tim Sweña
* **Status:** Proposed
* **Date:** 2026-11-30

## Overview

Adzuki will replace its dual Kotlin (Jetpack Compose) and Rust (UniFFI) stack with an end-to-end Rust architecture using Tauri v2 and a Leptos client-side rendered (CSR) frontend across desktop and Android. The core parsing, ledger state, and query logic will be isolated into a pure "sans-IO" Rust library (`adzuki-core`). The functional core operates on in-memory buffers and publishes batched file read requests to the host platform shell, accommodating desktop POSIX filesystem calls and Android Storage Access Framework (SAF) folder URIs through a unified event-driven interface.

The MVP provides a read-only, spreadsheet-style postings viewer to answer the question: "Did you log this expense yet?" The viewer displays ledger postings filtered by account and date range, backed by backend-driven pagination. The engine surfaces structured syntax errors and warnings with high prominence, alerting the user whenever parse or balance issues prevent reliable accounting conclusions.

## Analysis

### Core Architecture & Event-Driven Batch Ingestion
Decoupling file I/O from ledger state allows Adzuki to run identically across desktop and Android. Following a sans-IO design (inspired by Crux), the functional core contains no `std::fs` or Android SAF code. When resolving a project root and recursive `include` directives:
1. The functional core evaluates pending directives and publishes batched `RequestFiles(Vec<PathBuf>)` events.
2. The platform shell (Tauri desktop via async filesystem I/O, or Tauri Android via SAF content streams) resolves the batch in parallel.
3. The platform shell returns raw byte/string buffers back to the core as ingestion events.

Batching file requests eliminates sequential round-trip latency across the Android JNI / SAF bridge.

### Parser Strategy: Retaining and Enhancing Adzuki's Parser
Adzuki will continue using its native Rust parser for the MVP rather than immediately migrating to `beancount-parser-lima`. The existing parser (`beancount_parser.rs`) will be enhanced to:
* Stop discarding the error vector currently returned by `beancount_parser::parse_beancount`.
* Retain source span information (file URI, line, column) for syntax errors and warnings.
* Treat comments as Markdown rather than enforcing a bespoke Knuth-style literate syntax pre-processor.

Adopting the Lima parser is deferred to future work due to technical blockers: Lima currently lacks sans-IO abstraction and does not retain full round-trip source fidelity in the presence of parse errors.

### State Management & IPC Query Pagination
To prevent frame drops and serialization bottlenecks across Tauri's JavaScript IPC bridge (`Wasm -> JS window.__TAURI__ -> Native IPC -> Rust Backend`), the functional core acts as the single source of truth for parsed ledger state:
* The core retains parsed transactions in an in-memory index.
* Filtering (by account prefix and date range) and pagination (cursor/offset and limit) execute natively inside the core.
* The Leptos frontend requests only the active page of matching rows (e.g., 50–100 items) along with total match counts, keeping IPC payloads compact.

### Mobile UI Adaptation
A dense spreadsheet grid with multiple columns (`Date`, `Flag`, `Payee`, `Narration`, `Account`, `Amount`, `Currency`) is unreadable on mobile screens without extensive horizontal scrolling. The Leptos frontend adapts based on viewport size:
* Desktop viewports (>= 768px): Multi-column virtualized data grid.
* Mobile viewports (< 768px): Two-line posting cards (Line 1: Date, Payee, Amount; Line 2: Account, Narration) that expand to full transaction details on tap.

### Diagnostic Visibility & Accounting Invariants
In accounting, an incomplete ledger cannot provide authoritative answers. If transactions fail to parse or entries do not balance, displaying partial results without warning risks false negatives (e.g., concluding an expense was never logged when it actually failed to parse).
* Prominent Warning Banner: The UI displays an unverified status banner whenever errors or balance failures exist in the loaded project.
* Diagnostics Drawer: Users can open a dedicated panel to inspect exact file paths, line numbers, and error descriptions.
* Toast Notifications: In compliance with workspace rules (`AGENTS.md`), any caught runtime exceptions or ingestion failures immediately trigger user-facing error toasts.

## Goals vs. Non-Goals

* **In-Scope Goals:**
  * Decommission Jetpack Compose, UniFFI, and custom literate block pre-processing.
  * Implement `adzuki-core` as a pure sans-IO library that emits batched file-read requests.
  * Update Adzuki's parser to capture and expose structured parse errors and warnings with source spans.
  * Support recursive `include` resolution via event-driven batch file loading.
  * In-memory ledger storage, filtering (account prefix, date range), and pagination logic inside `adzuki-core`.
  * Leptos CSR frontend with adaptive desktop spreadsheet and mobile card layouts.
  * Tauri v2 desktop application using POSIX file ingestion.
  * Tauri v2 Android application bridging Android Storage Access Framework (SAF) tree URIs.
  * Prominent ledger integrity banners and an inline diagnostics drawer for syntax errors.
  * Error toasts for any runtime exceptions caught in the Android app.

* **Out-of-Scope Non-Goals:**
  * Write operations, transaction editing, or file modifications (strictly read-only for MVP).
  * Direct financial reporting views (balance sheets, income statements, trial balances).
  * Migration to external parser dependencies (Lima deferred).
  * Persistent database storage (SQLite) or disk caching; ledger state is loaded into memory on session start.
  * Full-text search across arbitrary metadata or complex boolean query expressions.

## Alternatives Weighed

* **Retaining Jetpack Compose via UniFFI:** Rejected by author to eliminate duplicate cross-platform UI implementations and reduce maintenance overhead for a single-person engineering team.
* **Migrating to `beancount-parser-lima` for MVP:** Rejected by author because Lima currently lacks sans-IO support and does not retain full round-trip information in the face of errors (tracked in [issue #68](https://github.com/tesujimath/beancount-parser-lima/issues/68)). Deferred to future iterations.
* **Passing Entire In-Memory Ledger Over IPC to Leptos Wasm:** Rejected during review due to serialization latency across WebView JS bridges on mobile devices; replaced with backend-side query filtering and paginated row transfer.
* **Silent Partial Parsing:** Rejected during review because failing to highlight unparsed or out-of-balance entries compromises audit integrity; replaced with prominent integrity warning banners.

## Key Decisions & Staging for Next Steps

* **Key Decisions:**
  1. *Parser Selection:* Retain and enhance Adzuki's native Rust parser to expose structured errors and warnings; treat comments as Markdown.
  2. *I/O Architecture:* Implement a Crux-inspired sans-IO core that emits batched file-read requests fulfilled by host shells.
  3. *State & Pagination:* Maintain ledger state and query pagination inside `adzuki-core`.
  4. *Frontend Technology:* Unified Leptos CSR application deployed via Tauri v2 for desktop and Android.
  5. *Integrity Display:* Prominent warning banners when errors or unbalances are detected.
* **Next Steps:**
  * Circulate RFC for review and feedback.
  * Resume formal design drafting via `/egm-draft docs/designs/tauri_leptos_mvp.md`.
