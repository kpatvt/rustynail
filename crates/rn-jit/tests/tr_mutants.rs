//! P8a: the every-mutant runner (docs/JIT_TRACE.md 9.7, 10.1).
//!
//! `rn_jit::tr::mutants::NAMES` is the frozen registry of deliberate bugs. Each task that owns the code a mutant
//! breaks injects it and names the tests that must catch it; this file is the whole-suite check. [`TABLE`] maps every
//! registered mutant to its detecting test(s) (test binary + test name, plus the environment the test needs).
//! `every_registered_mutant_is_caught` then, for every mutant, computes the result instead of asserting it by hand:
//!
//! 1. every detecting test is run in a child process WITHOUT a mutant and must pass (the baseline);
//! 2. every detecting test is run in a child process with `RUSTYNAIL_JIT_MUT=<name>`; the mutant is *caught* iff at
//!    least one of its tests fails (assertion, crash or timeout);
//! 3. an *injected* mutant (its `mutants::active("name")` site exists in `src/tr`, or in rn-core for the two VM
//!    mutants) with no detecting test, or not caught, fails the run. A mutant whose injection site does not exist
//!    yet is reported as `not injected (owner task)`: P7 (`alias_*`, `fwd_across_store`, `cse_across_store`,
//!    `peel_subst_stale`, `abc_with_store`, `nonslot_phi_skip`), F5, F7a, F8. `TR_MUT_STRICT=1` (the F9 gate) turns
//!    those into failures too.
//!
//! The detecting tests live in the other `tr_*` binaries (built on demand with a nested `cargo test --no-run`, same
//! features); tests that need `t15_oracle` (`hooked_head_no_trap`, the count-model comparisons, this task's identity
//! probes) are skipped, and reported as such, in a build without that feature. Run: `systemd-run --user --scope -q -p
//! MemoryMax=8G -p MemorySwapMax=0 timeout 3000 cargo test -p rn-jit --features tr_mutants,t15_oracle --test tr_mutants
//! -- --nocapture </dev/null`. Knobs: `TR_MUT_ONLY=<substr>` selects mutants, `TR_MUT_SKIP=a,b` leaves some out, `TR_MUT_STRICT=1`, `TR_MUT_V=1`
//! (print child output of the tests that were not caught).
//!
//! The FULL runner under the 8 GB cap (all mutants, a few hours): build once, then run sharded in one memory-capped scope; see docs/JIT_TESTING.md.
//! Resource knobs: `TR_MUT_JOBS` (test binaries in parallel, default 2), `TR_MUT_BUILD_JOBS` (nested cargo, 4), `TR_MUT_MEM_MB` (RLIMIT_AS of
//! each test binary, 4096), `TR_CORE_MEM_MB` (RLIMIT_AS of each tr_core job child, 2048), `TR_CORE_JOBS`; `TR_MUT_SHARD=i/n`,
//! `TR_MUT_RESULTS=file` (one line per finished mutant: name, caught|SURVIVED, tests, seconds), `TR_MUT_ORDER=file` (longest
//! mutants first, `name<TAB>seconds` lines), `TR_MUT_STOP_AT_FIRST=1` (stop a mutant's tests at the first failure), `TR_MUT_RESUME=1` (skip those recorded as caught). A mutant none of whose
//! tests fails prints `SURVIVED`.
#![cfg(feature = "trace")]

use rn_jit::tr::mutants::NAMES;
use std::collections::BTreeSet;

/// How a test is run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    /// Any `tr_mutants` build.
    Plain,
    /// Needs rn-jit's `t15_oracle` feature (the test does not exist without it).
    Oracle,
}

/// One detecting test: `bin` is the integration-test target, `test` the exact test name (`*`: the whole binary,
/// minus the `mutants_are_caught` runners), `env` extra variables of the child.
#[cfg_attr(not(all(feature = "tr_mutants", not(miri))), allow(dead_code))]
struct Det {
    bin: &'static str,
    test: &'static str,
    need: Need,
    env: &'static [(&'static str, &'static str)],
}

const fn d(bin: &'static str, test: &'static str) -> Det {
    Det {
        bin,
        test,
        need: Need::Plain,
        env: &[],
    }
}
const fn o(bin: &'static str, test: &'static str) -> Det {
    Det {
        bin,
        test,
        need: Need::Oracle,
        env: &[],
    }
}

#[cfg_attr(not(all(feature = "tr_mutants", not(miri))), allow(dead_code))]
struct Row {
    name: &'static str,
    /// The task that owns the injection point (documentation, and the text of "not injected").
    owner: &'static str,
    dets: &'static [Det],
}

/// A short leash for the tests of this task that run child processes of their own (a mutated trace may loop forever).
const LEASH: &[(&str, &str)] = &[("TR_CORE_TIMEOUT", "100"), ("TR_P8A_TIMEOUT", "100")];
const fn dl(bin: &'static str, test: &'static str) -> Det {
    Det {
        bin,
        test,
        need: Need::Plain,
        env: LEASH,
    }
}
const fn ol(bin: &'static str, test: &'static str) -> Det {
    Det {
        bin,
        test,
        need: Need::Oracle,
        env: LEASH,
    }
}

/// The P7 / F-task rows are listed with whole-binary detection so that the moment their injection sites appear the
/// runner exercises them (`tr_passes`, `tr_loop`); the owner may replace them by exact test names.
const P7_BINS: &[Det] = &[d("tr_passes", "*"), d("tr_loop", "*")];

const TABLE: &[Row] = &[
    // snapshots, counting, landing labels
    Row {
        name: "snap_drop_last",
        owner: "P3a",
        dets: &[
            d("tr_record", "ir_replay_matches_the_interpreter"),
            dl("tr_core", "mutant_probe_live_programs"),
            ol("tr_oracle", "mutant_probe"),
        ],
    },
    Row {
        name: "snap_prune_dead",
        owner: "P3a",
        dets: &[
            d("tr_record", "ir_replay_matches_the_interpreter"),
            dl("tr_core", "mutant_probe_live_programs"),
            ol("tr_oracle", "mutant_probe"),
        ],
    },
    Row {
        name: "refund_off_by_one",
        owner: "P3a",
        dets: &[
            d("tr_record", "count_model_is_exact"),
            d("tr_record", "ir_replay_matches_the_interpreter"),
            o("tr_record_count", "tier1_count_failures_match_the_snapshots"),
            ol("tr_identity", "mutant_probe"),
            ol("tr_oracle", "mutant_probe"),
        ],
    },
    Row {
        name: "land_pre_mid_swap",
        owner: "P3a",
        dets: &[
            d("tr_record", "count_model_is_exact"),
            d("tr_record", "ir_replay_matches_the_interpreter"),
            o("tr_record_count", "tier1_guard_exits_match_the_snapshots"),
            ol("tr_identity", "mutant_probe"),
            ol("tr_oracle", "mutant_probe"),
        ],
    },
    Row {
        name: "budget_no_check",
        owner: "P5b",
        dets: &[
            d("tr_asm", "hand_budget_charge_and_exit_value"),
            d("tr_asm", "emu_peeled_matches_interp"),
            ol("tr_identity", "mutant_probe"),
        ],
    },
    Row {
        name: "budget_no_store",
        owner: "P5b",
        dets: &[
            d("tr_asm", "hand_budget_charge_and_exit_value"),
            d("tr_asm", "emu_rolled_matches_interp"),
            ol("tr_identity", "mutant_probe"),
        ],
    },
    // register allocation and exits
    Row {
        name: "phi_skip_move",
        owner: "P5a",
        dets: &[d("tr_ra", "allocation_matches_interpreter"), d("tr_ra", "swap_cycles")],
    },
    Row {
        name: "phi_swap",
        owner: "P5a",
        dets: &[
            d("tr_ra", "phi_swap_cycles"),
            d("tr_ra", "parallel_moves_match_simultaneous_assignment"),
        ],
    },
    Row {
        name: "spill_no_reload",
        owner: "P5a",
        dets: &[d("tr_ra", "pressure"), d("tr_ra", "allocation_matches_interpreter")],
    },
    Row {
        name: "exit_rename_ignored",
        owner: "P5a",
        dets: &[
            d("tr_ra", "shared_snapshots_keep_exit_maps_identical"),
            d("tr_ra", "allocation_matches_interpreter"),
        ],
    },
    Row {
        name: "fcmp_negated",
        owner: "P5b",
        dets: &[d("tr_asm", "emu_peeled_matches_interp")],
    },
    // folding, aliasing, forwarding, CSE
    Row {
        name: "fold_nan",
        owner: "P2",
        dets: &[
            d("tr_passes", "float_folds_never_decide_nan_or_signed_zero"),
            d("tr_passes", "float_const_folds_equal_the_vm_arithmetic_or_stay"),
        ],
    },
    Row {
        name: "fold_x_plus_zero",
        owner: "P2",
        dets: &[
            d("tr_passes", "float_folds_never_decide_nan_or_signed_zero"),
            d("tr_passes", "float_identities_differential"),
        ],
    },
    Row {
        name: "alias_may_as_no",
        owner: "P7",
        dets: P7_BINS,
    },
    Row {
        name: "alias_upval_by_index",
        owner: "P7",
        dets: P7_BINS,
    },
    Row {
        name: "fwd_across_store",
        owner: "P7",
        dets: P7_BINS,
    },
    Row {
        name: "alias_maytable_as_must",
        owner: "P7",
        dets: P7_BINS,
    },
    Row {
        name: "cse_across_store",
        owner: "P7",
        dets: P7_BINS,
    },
    Row {
        name: "tbar_skip",
        owner: "P5b",
        dets: &[
            d(
                "tr_asm",
                "hand_tbar_calls_the_barrier_exactly_for_black_tables_and_white_values",
            ),
            d("tr_asm", "e2e_tbar_in_an_incremental_gc_cycle"),
        ],
    },
    // entry checks, guards, polls
    Row {
        name: "entry_no_extent",
        owner: "P5b",
        dets: &[d("tr_asm", "hand_entry_checks_tr6")],
    },
    Row {
        name: "entry_no_ci_spare",
        owner: "P5b",
        dets: &[d("tr_asm", "hand_entry_checks_tr6")],
    },
    Row {
        name: "entry_no_typecheck",
        owner: "P5b",
        dets: &[
            d("tr_asm", "emu_peeled_matches_interp"),
            d(
                "tr_asm",
                "hand_entry_failure_bookkeeping_follows_the_free_peel_rule",
            ),
        ],
    },
    Row {
        name: "callee_guard_skip",
        owner: "P3b",
        dets: &[d("tr_record_calls", "callee_identity_guards_are_recorded")],
    },
    Row {
        name: "upval_range_skip",
        owner: "P3a",
        dets: &[
            d("tr_record", "upvalue_accesses_have_the_range_guard"),
            d("tr_record", "upvalue_range_guard_exits"),
        ],
    },
    Row {
        name: "poll_skip",
        owner: "P5b",
        dets: &[d("tr_asm", "hand_poll_trap_and_interrupt")],
    },
    // frames, lifetime
    Row {
        name: "frame_savedpc_caller_off",
        owner: "P4",
        dets: &[
            d("tr_exit", "restore_matches_the_model_for_0_to_4_frames"),
            d("tr_exit", "twin_restore_equals_the_interpreter_for_0_to_4_frames"),
        ],
    },
    Row {
        name: "frame_nresults_off",
        owner: "P4",
        dets: &[
            d("tr_exit", "restore_matches_the_model_for_0_to_4_frames"),
            d("tr_exit", "twin_restore_equals_the_interpreter_for_0_to_4_frames"),
        ],
    },
    Row {
        name: "dep_edge_skip",
        owner: "P6",
        dets: &[
            d(
                "tr_runtime",
                "lifetime_freeing_an_inlined_callee_flushes_the_dependent_trace",
            ),
            d(
                "tr_runtime",
                "lifetime_a_dependency_freed_during_a_recording_aborts_it",
            ),
        ],
    },
    Row {
        name: "flush_in_handler",
        owner: "P6",
        dets: &[
            d(
                "tr_runtime",
                "deferred_flush_requested_inside_the_exit_handler_runs_at_the_next_safe_point",
            ),
            d("tr_runtime", "deferred_flush_api_semantics"),
            d(
                "tr_runtime",
                "a_collection_inside_the_exit_handler_does_not_free_the_running_trace",
            ),
            d(
                "tr_exit",
                "handler::flush_requested_inside_the_handler_is_deferred_and_the_trace_memory_stays_valid",
            ),
        ],
    },
    Row {
        name: "peel_subst_stale",
        owner: "P7",
        dets: P7_BINS,
    },
    // sinking (F8), inlined frames, hooks, validation, memory accounting
    Row {
        name: "sink_escape_ignored",
        owner: "S0",
        dets: &[dl("tr_core", "sink_programs_run_on_traces")],
    },
    Row {
        name: "sink_store_order",
        owner: "S0",
        dets: &[dl("tr_core", "sink_programs_run_on_traces")],
    },
    Row {
        name: "sink_slots_after_alloc",
        owner: "S0",
        dets: &[dl("tr_core", "sink_programs_run_on_traces")],
    },
    Row {
        name: "sink_no_gcstp",
        owner: "S0",
        dets: &[dl("tr_core", "sink_programs_run_on_traces"), dl("tr_core", "sink_programs_under_gc_stress")],
    },
    Row {
        name: "popped_frame_drop",
        owner: "P3b",
        dets: &[
            d("tr_record_calls", "popped_frame_slots_stay_in_snapshots"),
            d("tr_record_calls", "ir_replay_matches_the_interpreter"),
        ],
    },
    Row {
        name: "native_room_skip",
        owner: "P3b",
        dets: &[d("tr_record_calls", "room_and_ci_conditions")],
    },
    Row {
        name: "native_ci_skip",
        owner: "P3b",
        dets: &[
            d("tr_record_calls", "room_and_ci_conditions"),
            d("tr_record_calls", "frames_and_snapshots_are_well_formed"),
        ],
    },
    Row {
        name: "hooked_head_no_trap",
        owner: "P1",
        dets: &[o("tr_hook", "recorder_log_equals_the_instruction_oracle")],
    },
    Row {
        name: "rec_no_validate",
        owner: "P3a",
        dets: &[
            d(
                "tr_record",
                "stale_context_is_rejected_by_the_recorder_validation",
            ),
            d(
                "tr_record_calls",
                "stale_context_in_a_reused_callee_frame_is_rejected",
            ),
        ],
    },
    Row {
        name: "phi_before_guard",
        owner: "P5a",
        dets: &[d("tr_ra", "loop_slice"), d("tr_ra", "allocation_matches_interpreter")],
    },
    Row {
        name: "vbytes_no_credit",
        owner: "F-memory",
        dets: &[d("t15_runtime", "a_failed_recompile_refunds_its_version_bytes")],
    },
    Row {
        name: "vbytes_no_limit_guard",
        owner: "F-memory",
        dets: &[d("t15_runtime", "memory_limit_refuses_a_promotion_and_the_nest_retries_later")],
    },
    // 5.4 (F7a)
    Row {
        name: "atouch_skip",
        owner: "F7a",
        dets: &[dl("tr_core", "mutant_probe_live_programs")],
    },
    Row {
        name: "atouch_hoisted",
        owner: "F7a",
        dets: &[dl("tr_core", "mutant_probe_live_programs")],
    },
    // C63: the `BITRAS`-clear guard that replaces an `ATOUCH` is not emitted
    Row {
        name: "atouch_guard_skip",
        owner: "C63",
        dets: &[d("tr_core", "alimit_guard_programs")],
    },
    Row {
        name: "forloop54_no_ctl_copy",
        owner: "F7a",
        dets: &[
            d("tr_record", "golden_ir_dumps"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    // v1.3
    Row {
        name: "entry_guard_past_store",
        owner: "P3b",
        dets: &[
            d("tr_record_calls", "entry_guard_snapshot_rules"),
            d("tr_record_calls", "nest_root_shape_and_entry_guard_rules"),
        ],
    },
    Row {
        name: "leave_trap_kept",
        owner: "P3a",
        dets: &[d("tr_record", "traps_are_clear_after_the_recording")],
    },
    Row {
        name: "nonslot_phi_skip",
        owner: "P7",
        dets: P7_BINS,
    },
    Row {
        name: "rolled_no_writeback",
        owner: "P5b",
        dets: &[
            d("tr_asm", "emu_rolled_matches_interp"),
            d("tr_asm", "e2e_traces_run_and_equal_the_interpreter"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "dep_edge_at_install",
        owner: "P3b",
        dets: &[
            d("tr_record_calls", "dep_edges_are_registered_when_inlining"),
        ],
    },
    Row {
        name: "cell_stale_version",
        owner: "F5",
        dets: &[d("tr_policy", "j4_respecialisation_rewrites_every_non_trace_cell")],
    },
    // P4c: exit restore (additive)
    Row {
        name: "exit_kcache_wrong",
        owner: "P4c",
        dets: &[
            d("tr_exit", "restore_matches_the_model_for_0_to_4_frames"),
            d("tr_exit", "twin_restore_equals_the_interpreter_for_0_to_4_frames"),
        ],
    },
    Row {
        name: "exit_top_off_by_one",
        owner: "P4c",
        dets: &[
            d("tr_exit", "restore_matches_the_model_for_0_to_4_frames"),
            d(
                "tr_exit",
                "twin_resume_from_the_restored_frames_equals_the_interpreter_alone",
            ),
        ],
    },
    Row {
        name: "exit_th_top_not_written",
        owner: "P4c",
        dets: &[
            d("tr_exit", "restore_matches_the_model_for_0_to_4_frames"),
            d("tr_exit", "twin_restore_equals_the_interpreter_for_0_to_4_frames"),
        ],
    },
    Row {
        name: "exit_refund_sign_flipped",
        owner: "P4c",
        dets: &[
            d("tr_exit", "restore_matches_the_model_for_0_to_4_frames"),
            d("tr_exit", "inline_stub_equals_restore_for_every_budget_kind"),
            ol("tr_identity", "mutant_probe"),
        ],
    },
    // P7b rows (exact detecting tests; the first two also run under the P7 whole-binary rows above).
    Row {
        name: "bounds_key_no_bound",
        owner: "P7b",
        dets: &[d("tr_loop", "bounds_checks_of_different_tables_are_kept")],
    },
    Row {
        name: "hdr_op_no_barrier",
        owner: "P7b",
        dets: &[d("tr_loop", "header_mutating_ops_stop_the_optimiser")],
    },
    Row {
        name: "forloop_step_guard_skip",
        owner: "P7b",
        dets: &[d("tr_loop", "recorded::forloop_records_a_step_guard")],
    },
    Row {
        name: "forloop_step_add_wrong",
        owner: "P7b",
        dets: &[d("tr_loop", "recorded::forloop_records_a_step_guard")],
    },
    Row {
        name: "cycle_stale_xmm",
        owner: "Q1",
        dets: &[d("tr_ra", "cycles_of_every_length_use_v7")],
    },
    // Q2: ineffective-trace rule
    Row {
        name: "ineffective_never",
        owner: "Q2",
        dets: &[dl("tr_core", "ineffective_trace_rule")],
    },
    // Q3: identical-regeneration rule
    Row {
        name: "identical_reinstall",
        owner: "Q3",
        dets: &[dl("tr_core", "identical_regeneration_is_not_installed")],
    },
    // F7a: the 5.4 `ATOUCH` assembly (a differential on random IR with hinted tables, and the end-to-end twins)
    Row {
        name: "alimit_touch",
        owner: "F7a",
        dets: &[
            d("tr_asm", "hand_atouch_follows_alimit_touch"),
            d("tr_asm", "emu_peeled_matches_interp"),
            d("tr_asm", "emu_rolled_matches_interp"),
        ],
    },
    // F1: the hash part (assembly differential on random IR, the optimiser's equivalence on random iterations, the
    // recorder's guards, the live `field_*` programs)
    Row {
        name: "hrefk_key_skip",
        owner: "F1",
        dets: &[
            d("tr_asm", "random_traces_cover_the_hash_ops"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "hrefk_lsize_skip",
        owner: "F1",
        dets: &[d("tr_record", "hash_ops_record_their_guards")],
    },
    Row {
        name: "hload_typecheck_skip",
        owner: "F1",
        dets: &[
            d("tr_asm", "random_traces_cover_the_hash_ops"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "hstore_oldcheck_skip",
        owner: "F1",
        dets: &[
            d("tr_asm", "random_traces_cover_the_hash_ops"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "hstore_oldcheck_dropped",
        owner: "F1",
        dets: &[
            d("tr_loop", "rolled_iterations_equal_peeled_traces"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "hstore_tbar_skip",
        owner: "F1",
        dets: &[
            d("tr_asm", "e2e_tbar_after_hstore_in_gc_cycles"),
            d("tr_record", "hash_ops_record_their_guards"),
        ],
    },
    Row {
        name: "alias_hashtab_as_must",
        owner: "F1",
        dets: &[
            d("tr_loop", "rolled_iterations_equal_peeled_traces"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "meta_flag_skip",
        owner: "F1",
        dets: &[
            d("tr_record", "hash_ops_record_their_guards"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "hash_nil_meta_skip",
        owner: "F1",
        dets: &[
            d("tr_record", "hash_ops_record_their_guards"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    // F2a: side traces (exit cells, side recording, count model of a mid-block start, link, family lifetime, prelude)
    Row {
        name: "side_budget_no_rem",
        owner: "F2a",
        dets: &[
            d("tr_record_calls", "side_recording_shape_and_count_model"),
            ol("tr_core", "instruction_count_identity"),
            ol("tr_oracle", "mutant_probe"),
        ],
    },
    Row {
        name: "side_start_refund",
        owner: "F2a",
        dets: &[
            d("tr_record_calls", "side_recording_shape_and_count_model"),
            ol("tr_core", "instruction_count_identity"),
            ol("tr_oracle", "mutant_probe"),
        ],
    },
    Row {
        name: "side_known_all",
        owner: "F2a",
        dets: &[
            d("tr_record_calls", "side_known_types_skip_typechecks"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "side_known_unmod_all",
        owner: "A1",
        dets: &[
            dl("tr_core", "mutant_probe_live_programs"),
            dl("tr_core", "a1_stack_tag_programs"),
        ],
    },
    Row {
        name: "tagskip_all",
        owner: "A1",
        dets: &[
            dl("tr_core", "mutant_probe_live_programs"),
            dl("tr_core", "a1_stack_tag_programs"),
        ],
    },
    Row {
        name: "tagskip_nil",
        owner: "A1",
        dets: &[
            dl("tr_core", "mutant_probe_live_programs"),
            dl("tr_core", "a1_stack_tag_programs"),
        ],
    },
    Row {
        name: "tagskip_entry_fail",
        owner: "A1",
        dets: &[
            dl("tr_core", "mutant_probe_live_programs"),
            dl("tr_core", "a1_stack_tag_programs"),
        ],
    },
    Row {
        name: "link2_sig_ignored",
        owner: "A2",
        dets: &[
            d("tr_asm", "hand_side_link2_needs_proof_signature_and_poll"),
            dl("tr_core", "a1_stack_tag_programs"),
        ],
    },
    Row {
        name: "link2_cell_stale_after_flush",
        owner: "A2",
        dets: &[d(
            "tr_runtime",
            "second_entry_cell_follows_the_head_and_is_cleared_by_a_flush",
        )],
    },
    Row {
        name: "entry2_skip_entry_ok",
        owner: "A2",
        dets: &[d("tr_asm", "hand_entry2_skips_only_the_type_checks")],
    },
    Row {
        name: "entry2_no_poll",
        owner: "A2",
        dets: &[d(
            "tr_asm",
            "hand_side_link2_needs_proof_signature_and_poll",
        )],
    },
    Row {
        name: "exit_cell_ignored",
        owner: "F2a",
        dets: &[dl("tr_core", "side_traces_install_and_run")],
    },
    Row {
        name: "side_cell_stale",
        owner: "F2a",
        dets: &[d(
            "tr_exit",
            "handler::side_traces_attach_to_exit_cells_detach_alone_and_flush_with_their_family",
        )],
    },
    Row {
        name: "side_family_flush_skip",
        owner: "F2a",
        dets: &[d(
            "tr_exit",
            "handler::side_traces_attach_to_exit_cells_detach_alone_and_flush_with_their_family",
        )],
    },
    Row {
        name: "side_link_no_poll",
        owner: "F2a",
        dets: &[d(
            "tr_asm",
            "hand_side_trace_link_polls_stores_the_budget_and_jumps_through_the_head_cell",
        )],
    },
    Row {
        name: "side_link_no_store",
        owner: "F2a",
        dets: &[
            d(
                "tr_asm",
                "hand_side_trace_link_polls_stores_the_budget_and_jumps_through_the_head_cell",
            ),
            ol("tr_core", "instruction_count_identity"),
        ],
    },
    Row {
        name: "side_interp_no_rem",
        owner: "F2a",
        dets: &[
            // (Q5: a small fixed family first: the long identity run alone was not a reliable detector in the runner)
            ol("tr_core", "side_recording_start_keeps_the_count_identity"),
            ol("tr_core", "instruction_count_identity"),
            ol("tr_oracle", "mutant_probe"),
        ],
    },
    Row {
        name: "side_maxside_ignored",
        owner: "F2a",
        dets: &[dl("tr_core", "side_traces_install_and_run")],
    },
    Row {
        name: "flush_keeps_cells",
        owner: "F2a",
        dets: &[d(
            "tr_exit",
            "handler::a_trace_flushed_inside_its_handler_leaves_its_cells_at_the_tier1_addresses",
        )],
    },
    Row {
        name: "ineffective_pct_ignored",
        owner: "F2a",
        dets: &[d(
            "tr_exit",
            "handler::ineffective_ratio_is_lower_with_a_type_guard_side_trace",
        )],
    },
    Row {
        name: "prelude_never",
        owner: "F2a",
        dets: &[dl("tr_core", "entry0_prelude")],
    },
    Row {
        name: "prelude_no_chain",
        owner: "F2a",
        dets: &[dl("tr_core", "side_traces_install_and_run")],
    },
    Row {
        name: "side_short_ignored",
        owner: "F2a",
        dets: &[dl("tr_core", "side_traces_install_and_run")],
    },
    Row {
        name: "nest_link_never",
        owner: "F2b",
        dets: &[dl("tr_core", "nest_links")],
    },
    Row {
        name: "side_untraced_retry",
        owner: "F2b",
        dets: &[dl("tr_core", "nest_links")],
    },
    Row {
        name: "side_forloop_end_abort",
        owner: "F2b",
        dets: &[dl("tr_core", "nest_for_loops")],
    },
    Row {
        name: "forprep_step_guard_skip",
        owner: "F2b",
        // (P-F: the literal-step guard is redundant, only the run-time-step sign guard it also skips is observable)
        dets: &[
            dl("tr_core", "nest_for_loops"),
            dl("tr_core", "pf_variable_step_loops"),
            d("tr_loop", "recorded::forprep_literal_and_variable_steps"),
        ],
    },
    Row {
        name: "frame_link_never",
        owner: "F2b",
        dets: &[dl("tr_core", "frame_links_and_stitches")],
    },
    Row {
        name: "frame_link_cell_ignored",
        owner: "F2b",
        dets: &[d(
            "tr_exit",
            "handler::a_linking_exit_continues_at_the_dispatch_cell_of_its_target",
        )],
    },
    Row {
        name: "stitch_never",
        owner: "F2b",
        dets: &[dl("tr_core", "frame_links_and_stitches")],
    },
    // F3: class-A helpers
    Row {
        name: "tnew_no_gc_check",
        owner: "F3",
        dets: &[d("tr_class_a", "tnew_exits_exactly_when_a_step_would_be_due")],
    },
    Row {
        name: "tnew_bytes_small",
        owner: "F3",
        dets: &[d("tr_class_a", "tnew_exits_exactly_when_a_step_would_be_due")],
    },
    Row {
        name: "newref_present_ok",
        owner: "F3",
        dets: &[d("tr_class_a", "newref_inserts_absent_keys_only")],
    },
    Row {
        name: "tnew_ne_guard_skip",
        owner: "F3",
        dets: &[dl("tr_core", "class_a_helpers_under_gc_stress")],
    },
    Row {
        name: "newref_ne_guard_skip",
        owner: "F3",
        dets: &[dl("tr_core", "class_a_helpers_run_on_traces")],
    },
    Row {
        name: "newref_no_newindex_guard",
        owner: "F3",
        dets: &[dl("tr_core", "class_a_helpers_run_on_traces")],
    },
    Row {
        name: "tlen_meta_skip",
        owner: "F3",
        dets: &[dl("tr_core", "class_a_helpers_run_on_traces")],
    },
    Row {
        name: "newref_model_stale",
        owner: "F3",
        dets: &[dl("tr_core", "class_a_helpers_run_on_traces")],
    },
    Row {
        name: "newref_header_safe",
        owner: "F3",
        dets: &[d("tr_loop", "header_mutating_ops_stop_the_optimiser")],
    },
    // F5: policy integration with J4 (TR19/TR19b)
    Row {
        name: "w_cell_skip",
        owner: "F5",
        dets: &[
            d("tr_policy", "cells_follow_head_state_and_nest_eligibility"),
            d("tr_policy", "promotion_blacks_the_cold_heads_of_the_nest"),
        ],
    },
    Row {
        name: "region_wait_stale",
        owner: "F5",
        dets: &[d("tr_policy", "a_black_head_whose_nest_is_traced_falls_into_tier_1")],
    },
    Row {
        name: "close_nest_keep_warm",
        owner: "F5",
        dets: &[d("tr_policy", "promotion_blacks_the_cold_heads_of_the_nest")],
    },
    Row {
        name: "nest_rule_skip",
        owner: "F5",
        dets: &[d("tr_policy", "the_nest_rule_hands_the_nest_to_j4")],
    },
    Row {
        name: "retired_freed_early",
        owner: "F5",
        dets: &[d("tr_policy", "j4_respecialisation_rewrites_every_non_trace_cell")],
    },
    Row {
        name: "nest_rule_inlined",
        owner: "F5",
        dets: &[d("tr_policy", "the_nest_rule_keeps_inner_traces_with_inlined_calls")],
    },
    // F3b: generic `for` (ipairs / next), SNEW / CONCAT, STRTO
    Row {
        name: "tfor_callee_guard_skip",
        owner: "F3b",
        dets: &[d("tr_record", "f3b_ops_record_their_guards"), dl("tr_core", "f3b_programs_run_on_traces")],
    },
    Row {
        name: "tnext_ne_guard_skip",
        owner: "F3b",
        dets: &[d("tr_record", "f3b_ops_record_their_guards"), dl("tr_core", "f3b_programs_run_on_traces")],
    },
    Row {
        name: "tnext_key_type_skip",
        owner: "F3b",
        dets: &[dl("tr_core", "f3b_programs_run_on_traces")],
    },
    Row {
        name: "snew_no_gc_check",
        owner: "F3b",
        dets: &[d("tr_class_a_f3b", "snew_exits_exactly_when_a_step_would_be_due")],
    },
    Row {
        name: "snew_bytes_small",
        owner: "F3b",
        dets: &[d("tr_class_a_f3b", "snew_exits_exactly_when_a_step_would_be_due")],
    },
    Row {
        name: "concat_no_gc_check",
        owner: "F3b",
        dets: &[d("tr_class_a_f3b", "concat_exits_exactly_when_a_step_would_be_due")],
    },
    Row {
        name: "concat_bytes_small",
        owner: "F3b",
        dets: &[d("tr_class_a_f3b", "concat_exits_exactly_when_a_step_would_be_due")],
    },
    Row {
        name: "concat_kind_skip",
        owner: "F3b",
        dets: &[d("tr_class_a_f3b", "concat_leaves_special_cases_to_the_interpreter")],
    },
    Row {
        name: "snew_ne_guard_skip",
        owner: "F3b",
        dets: &[d("tr_record", "f3b_ops_record_their_guards"), dl("tr_core", "f3b_programs_under_gc_stress")],
    },
    Row {
        name: "concat_ne_guard_skip",
        owner: "F3b",
        dets: &[d("tr_record", "f3b_ops_record_their_guards"), dl("tr_core", "f3b_programs_under_gc_stress")],
    },
    Row {
        name: "concat_conv_slot_skip",
        owner: "F3b",
        dets: &[d("tr_record", "f3b_ops_record_their_guards")],
    },
    Row {
        name: "strto_ne_guard_skip",
        owner: "F3b",
        dets: &[dl("tr_core", "f3b_programs_run_on_traces")],
    },
    Row {
        name: "strto_mode_swap",
        owner: "F3b",
        dets: &[dl("tr_core", "f3b_programs_run_on_traces")],
    },
    Row {
        name: "tfor54_no_ctl_copy",
        owner: "F3b",
        dets: &[dl("tr_core", "f3b_programs_run_on_traces")],
    },
    Row {
        name: "tfor_lua_ret_cost_skip",
        owner: "Q",
        dets: &[dl("tr_core", "tfor_lua_iterator_keeps_the_count_identity")],
    },
    Row {
        name: "concat_key_traced",
        owner: "F3b",
        dets: &[d("tr_record", "f3b_ops_record_their_guards")],
    },
    // P-E: inlined vararg callees and `select`
    Row {
        name: "tail_flag_skip",
        owner: "F4",
        dets: &[dl("tr_core", "f4_programs_run_on_traces")],
    },
    Row {
        name: "exit_top_ignored",
        owner: "F4",
        dets: &[d("tr_exit", "restore_matches_the_model_for_0_to_4_frames"), dl("tr_core", "f4_unroll_limits_and_the_exit_beyond")],
    },
    Row {
        name: "exit_top_off_by_one_slot",
        owner: "F4",
        dets: &[d("tr_exit", "restore_matches_the_model_for_0_to_4_frames"), dl("tr_core", "f4_unroll_limits_and_the_exit_beyond")],
    },
    Row {
        name: "snap_top_dropped",
        owner: "F4",
        dets: &[d("tr_record_calls", "multret_consumers_carry_top"), dl("tr_core", "f4_unroll_limits_and_the_exit_beyond")],
    },
    Row {
        name: "top_count_off",
        owner: "F4",
        dets: &[d("tr_record_calls", "ir_replay_matches_the_interpreter"), dl("tr_core", "f4_programs_run_on_traces")],
    },
    Row {
        name: "unroll_off_by_one",
        owner: "F4",
        dets: &[d("tr_record_calls", "recursion_unrolls_to_the_limit_and_exits_beyond")],
    },
    Row {
        name: "tail_args_not_moved",
        owner: "F4",
        dets: &[d("tr_record_calls", "ir_replay_matches_the_interpreter"), dl("tr_core", "f4_programs_run_on_traces")],
    },
    Row {
        name: "tail_nil_fill_skip",
        owner: "F4",
        dets: &[d("tr_record_calls", "ir_replay_matches_the_interpreter"), dl("tr_core", "f4_programs_run_on_traces")],
    },
    // S0: allocation sinking, TR3b writeback
    Row {
        name: "sink_vbytes_zero",
        owner: "S0",
        dets: &[dl("tr_core", "sink_byte_count_matches_the_interpreter")],
    },
    Row {
        name: "sink_no_uncharge",
        owner: "S0",
        dets: &[dl("tr_core", "sink_byte_count_matches_the_interpreter")],
    },
    Row {
        name: "wb_loaded_slot_stored",
        owner: "S0",
        dets: &[dl("tr_core", "sink_programs_run_on_traces")],
    },
    Row {
        name: "sink_mem_error_dropped",
        owner: "F8",
        dets: &[dl("tr_core", "sink_materialise_alloc_failure_raises_memory_error")],
    },
    Row {
        name: "rec_no_watch",
        owner: "F8",
        dets: &[dl("tr_core", "sink_programs_under_gc_stress")],
    },
    // P-A: `__index` chains (absent-key proof HMISS, metatable and `__index` guards, end-of-chain flag guard)
    Row {
        name: "hmiss_skip",
        owner: "P-A",
        dets: &[
            d("tr_record", "index_chain_records_its_guards"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "hmiss_lsize_skip",
        owner: "P-A",
        dets: &[
            d("tr_record", "index_chain_records_its_guards"),
        ],
    },
    Row {
        name: "hmiss_next_skip",
        owner: "P-A",
        dets: &[
            d("tr_asm", "random_traces_cover_the_hash_ops"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "hmiss_key_skip",
        owner: "P-A",
        dets: &[
            d("tr_asm", "random_traces_cover_the_hash_ops"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "index_mt_null_skip",
        owner: "P-A",
        dets: &[
            d("tr_record", "index_chain_records_its_guards"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "index_tab_typecheck_skip",
        owner: "P-A",
        dets: &[
            d("tr_record", "index_chain_records_its_guards"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "index_nilnode_skip",
        owner: "P-A",
        dets: &[
            d("tr_record", "index_chain_records_its_guards"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    Row {
        name: "chain_end_skip",
        owner: "P-A",
        dets: &[
            d("tr_record", "index_chain_records_its_guards"),
            dl("tr_core", "mutant_probe_live_programs"),
        ],
    },
    // P-E: inlined vararg callees and `select`
    Row {
        name: "vararg_nextra_off",
        owner: "P-E",
        dets: &[d("tr_exit", "restore_matches_the_model_for_0_to_4_frames")],
    },
    Row {
        name: "vararg_room_skip",
        owner: "P-E",
        dets: &[d("tr_record_calls", "vararg_room_and_layout")],
    },
    Row {
        name: "vararg_orig_not_nilled",
        owner: "P-E",
        dets: &[d("tr_record_calls", "vararg_replay_matches_the_interpreter")],
    },
    Row {
        name: "vararg_delta_off",
        owner: "P-E",
        dets: &[d("tr_record_calls", "vararg_replay_matches_the_interpreter")],
    },
    Row {
        name: "vararg_ret_dest",
        owner: "P-E",
        dets: &[d("tr_record_calls", "vararg_replay_matches_the_interpreter")],
    },
    Row {
        name: "vararg_first_nil",
        owner: "P-E",
        dets: &[d("tr_record_calls", "vararg_replay_matches_the_interpreter")],
    },
    Row {
        name: "vararg_top_off",
        owner: "P-E",
        dets: &[d("tr_record_calls", "vararg_replay_matches_the_interpreter")],
    },
    Row {
        name: "select_guard_skip",
        owner: "P-E",
        dets: &[d("tr_record_calls", "select_selectors_are_guarded")],
    },
    Row {
        name: "select_count_off",
        owner: "P-E",
        dets: &[d("tr_record_calls", "vararg_replay_matches_the_interpreter")],
    },
    Row {
        name: "select_index_off",
        owner: "P-E",
        dets: &[d("tr_record_calls", "vararg_replay_matches_the_interpreter")],
    },
    // P-E2: function-entry roots and `table.pack`
    Row {
        name: "fn_exits_not_pre",
        owner: "P-E2",
        dets: &[dl("tr_core", "fn_root_with_a_dead_path_is_flushed_ineffective")],
    },
    Row {
        name: "fn_ineff_pct_ignored",
        owner: "P-E2",
        dets: &[dl("tr_core", "fn_root_with_a_mixed_path_is_flushed_ineffective")],
    },
    Row {
        name: "pack_asize_off",
        owner: "P-E2",
        dets: &[dl("tr_core", "pe2_programs_run_on_traces")],
    },
    Row {
        name: "pack_n_off",
        owner: "P-E2",
        dets: &[dl("tr_core", "pe2_programs_run_on_traces")],
    },
    Row {
        name: "fn_head_calls_ignored",
        owner: "P-E2",
        dets: &[d("tr_runtime", "a_loop_free_function_without_a_call_has_no_entry_head")],
    },
    Row {
        name: "fn_side_at_return",
        owner: "P-E2",
        dets: &[dl("tr_core", "fn_root_final_exit_gets_no_side_trace")],
    },
    Row {
        name: "fn_head_tbc_ignored",
        owner: "P-E2",
        dets: &[Det {
            bin: "tr_oracle",
            test: "oracle_exits",
            need: Need::Oracle,
            env: &[("TR_CORE_TIMEOUT", "100"), ("TR_P8A_TIMEOUT", "100"), ("TR_P8A_ONLY", "meta_09_close"), ("TR_P8A_LIMITS", "fnroot=1")],
        }],
    },
    Row {
        name: "fn_short_budget_ignored",
        owner: "P-E2",
        dets: &[dl("tr_core", "fn_root_short_recordings_blacklist_the_head")],
    },
    Row {
        name: "lib_ne_guard_skip",
        owner: "P-B",
        dets: &[dl("tr_record", "pb_ops_record_their_guards")],
    },
    Row {
        name: "lib_bytes_small",
        owner: "P-B",
        dets: &[dl("tr_class_a_pb", "lib_helpers_exit_exactly_when_a_step_would_be_due")],
    },
    Row {
        name: "lib_no_gc_check",
        owner: "P-B",
        dets: &[
            dl("tr_class_a_pb", "lib_helpers_exit_exactly_when_a_step_would_be_due"),
            dl("tr_core", "bm_mtype_gc_matrix"),
        ],
    },
    Row {
        name: "lib_kind_skip",
        owner: "P-B",
        dets: &[dl("tr_class_a_pb", "lib_sub_long_strings_and_the_result_kind")],
    },
    Row {
        name: "sub_start_off",
        owner: "P-B",
        dets: &[dl("tr_class_a_pb", "lib_sub_follows_the_c_function")],
    },
    Row {
        name: "byte_plus1_skip",
        owner: "P-B",
        dets: &[dl("tr_class_a_pb", "lib_byte_is_the_byte_plus_one")],
    },
    Row {
        name: "type_closure_unchecked",
        owner: "P-B",
        dets: &[dl("tr_class_a_pb", "lib_type_checks_the_closure")],
    },
    Row {
        name: "tostr_meta_skip",
        owner: "P-B",
        dets: &[dl("tr_class_a_pb", "lib_tostr_leaves_numbers_with_metatables_alone")],
    },
    Row {
        name: "tinsert_meta_skip",
        owner: "P-B",
        dets: &[dl("tr_record", "pb_ops_record_their_guards")],
    },
    Row {
        name: "streq_guard_skip",
        owner: "P-B",
        dets: &[dl("tr_record", "pb_ops_record_their_guards")],
    },
    Row {
        name: "tlen_str_wide",
        owner: "P-B",
        dets: &[dl("tr_core", "pb_programs_run_on_traces")],
    },
    Row {
        name: "storm_guard_skip",
        owner: "P-B",
        dets: &[dl("tr_record", "pb_storm_guard_aborts_allocating_loops")],
    },
    Row {
        name: "storm_rule_skip",
        owner: "P-B",
        dets: &[dl("tr_core", "pb_alloc_storm_gives_the_loop_back")],
    },
    Row {
        name: "storm_site_skip",
        owner: "P-B",
        dets: &[dl("tr_exit", "pb_allocation_guards_are_alloc_sites")],
    },
    // P-F: run-time loop steps
    Row {
        name: "forloop_step_always_var",
        owner: "P-F",
        dets: &[d("tr_loop", "recorded::forloop_records_a_step_guard")],
    },
    Row {
        name: "forloop_step_always_lit",
        owner: "P-F",
        dets: &[
            d("tr_loop", "recorded::forloop_variable_step_is_not_a_constant"),
            dl("tr_core", "pf_variable_step_loops"),
        ],
    },
    Row {
        name: "forprep_step_always_lit",
        owner: "P-F",
        dets: &[
            d("tr_loop", "recorded::forprep_literal_and_variable_steps"),
            dl("tr_core", "pf_variable_step_loops"),
        ],
    },
    Row {
        name: "forprep_var_sign_skip",
        owner: "P-F",
        dets: &[
            d("tr_loop", "recorded::forprep_literal_and_variable_steps"),
            dl("tr_core", "pf_variable_step_loops"),
        ],
    },
    Row {
        name: "sidemin_default_ignored",
        owner: "P-F",
        dets: &[dl("tr_policy", "pf_process_default_sidemin")],
    },
    Row {
        name: "forprep_huge_diff_record",
        owner: "P-F",
        dets: &[dl("tr_core", "pf_variable_step_loops")],
    },
    Row {
        name: "poll_exit_no_trap",
        owner: "P-L",
        dets: &[dl("tr_poll", "raised_poll_word_is_consumed_by_one_poll_exit")],
    },
    Row {
        name: "poll_exit_flag_kept",
        owner: "P-L",
        dets: &[dl("tr_poll", "raised_poll_word_is_consumed_by_one_poll_exit")],
    },
    Row {
        name: "exit_mem_counter_no_divert",
        owner: "P-L",
        dets: &[dl("tr_core", "pl_exit_counter_in_memory_without_a_free_register")],
    },
    Row {
        name: "exit_mem_counter_no_count",
        owner: "P-L",
        dets: &[dl("tr_core", "pl_exit_counter_in_memory_without_a_free_register")],
    },
    Row {
        name: "mod_pow2_mask_k",
        owner: "P-N",
        dets: &[dl("tr_core", "pn_pow2_divmod")],
    },
    Row {
        name: "idiv_pow2_logical",
        owner: "P-N",
        dets: &[dl("tr_core", "pn_pow2_divmod")],
    },
    Row {
        name: "land_type_check_skip",
        owner: "P-X",
        dets: &[dl("tr_core", "px_typed_landing_labels"), dl("tr_core", "pm4_recursion_typed_landing")],
    },
    Row {
        name: "strmt_flush_skip",
        owner: "P-V",
        dets: &[dl("tr_core", "pv_string_methods")],
    },
    Row {
        name: "rec_push_no_ci_next",
        owner: "P-M3",
        dets: &[dl("tr_core", "pm3_programs_run_on_traces")],
    },
    Row {
        name: "rec_push_top_off",
        owner: "P-M3",
        dets: &[dl("tr_core", "pm3_programs_run_on_traces")],
    },
    Row {
        name: "rec_push_callstatus_off",
        owner: "P-M3",
        dets: &[dl("tr_core", "pm3_programs_run_on_traces")],
    },
    Row {
        name: "rec_push_savedpc_off",
        owner: "P-M3",
        dets: &[dl("tr_core", "pm3_programs_run_on_traces")],
    },
    Row {
        name: "rec_ret_site_unchecked",
        owner: "P-M3",
        dets: &[dl("tr_core", "pm3_programs_run_on_traces")],
    },
    Row {
        name: "rec_ret_base_off",
        owner: "P-M3",
        dets: &[dl("tr_core", "pm3_programs_run_on_traces")],
    },
    Row {
        name: "rec_inner_room_skip",
        owner: "P-M3",
        dets: &[dl("tr_core", "pm3_programs_run_on_traces")],
    },
    Row {
        name: "pcall_impure_ignored",
        owner: "P-O",
        dets: &[d("tr_record_calls", "pcall_bodies_with_effects_before_a_guard_abort")],
    },
    Row {
        name: "pcall_shift_off",
        owner: "P-O",
        dets: &[d("tr_record_calls", "pcall_room_ci_and_snapshots"), dl("tr_core", "po_protected_calls")],
    },
    Row {
        name: "pcall_ccalls_skip",
        owner: "P-O",
        dets: &[d("tr_record_calls", "pcall_room_ci_and_snapshots")],
    },
    Row {
        name: "pcall_room_skip",
        owner: "P-O",
        dets: &[d("tr_record_calls", "pcall_room_ci_and_snapshots")],
    },
    Row {
        name: "ccalls_guard_off",
        owner: "P-O",
        dets: &[d("tr_class_a_pb", "lib_ccalls_follows_the_c_stack_depth")],
    },
    Row {
        name: "ccalls_inline_off_by_one",
        owner: "BUNDLE-D",
        dets: &[d("tr_core", "bd_ccalls_programs")],
    },
    Row {
        name: "armm_never",
        owner: "BUNDLE-D",
        dets: &[d("tr_bd", "bd_armm_lowering")],
    },
    Row {
        name: "armm_count_skip",
        owner: "BUNDLE-D",
        dets: &[o("tr_core", "bd_armm_programs")],
    },
    Row {
        name: "armm_land_skip",
        owner: "BUNDLE-D",
        dets: &[d("tr_core", "bd_armm_programs")],
    },
    Row {
        name: "armm_pay_skip",
        owner: "BUNDLE-D",
        dets: &[o("tr_core", "bd_armm_programs")],
    },
    Row {
        name: "armm_dst_off",
        owner: "BUNDLE-D",
        dets: &[d("tr_core", "bd_armm_programs")],
    },
    Row {
        name: "stitch_side_empty",
        owner: "BUNDLE-F",
        dets: &[dl("tr_core", "bf_stitch0_programs")],
    },
    Row {
        name: "fd_room_extent_off",
        owner: "BUNDLE-F",
        dets: &[dl("tr_core", "bf_fibdiet_programs")],
    },
    Row {
        name: "sbump2_never",
        owner: "BUNDLE-D",
        dets: &[d("tr_bd", "bd_sbump2_rule")],
    },
    Row {
        name: "sbump2_unbounded",
        owner: "BUNDLE-D",
        dets: &[d("tr_bd", "bd_sbump2_rule")],
    },
    // ---- BUNDLE-H1 ----
    Row {
        name: "hrefi_mod_size",
        owner: "BUNDLE-H1",
        dets: &[d("tr_core", "h1_int_keys_do_not_exit_per_key")],
    },
    Row {
        name: "hrefi_lsize_skip",
        owner: "BUNDLE-H1",
        dets: &[d("tr_record_calls", "h1_int_hash_keys_record_the_integer_hrefv")],
    },
    Row {
        name: "hashint_nil_meta_skip",
        owner: "BUNDLE-H1",
        dets: &[d("tr_core", "h1_hash_int_keys")],
    },
    Row {
        name: "hashint_newindex_skip",
        owner: "BUNDLE-H1",
        dets: &[d("tr_core", "h1_hash_int_keys")],
    },
    Row {
        name: "iabs_meta_skip",
        owner: "H1b",
        dets: &[d("tr_record_calls", "h1b_absent_int_key_records_its_guards"), d("tr_core", "h1b_int_absent")],
    },
    Row {
        name: "iabs_array_guard_skip",
        owner: "H1b",
        dets: &[d("tr_record_calls", "h1b_absent_int_key_records_its_guards"), d("tr_core", "h1b_int_absent")],
    },
    Row {
        name: "iabs_lsize_skip",
        owner: "H1b",
        dets: &[d("tr_record_calls", "h1b_absent_int_key_records_its_guards"), d("tr_core", "h1b_int_absent")],
    },
    Row {
        name: "fnpromo_kl_keep",
        owner: "H1b",
        dets: &[d("tr_core", "fn_root_short_recordings_blacklist_the_head")],
    },
    Row {
        name: "fcfn_family_excluded",
        owner: "BUNDLE-H1",
        dets: &[d("tr_core", "h1_towers_frame_sides")],
    },
    Row {
        name: "fcfn_cells_off",
        owner: "BUNDLE-H1",
        dets: &[d("tr_core", "h1_towers_frame_sides")],
    },
    Row {
        name: "fck_ignored",
        owner: "BUNDLE-H1",
        dets: &[d("tr_core", "h1_frame_side_thresholds")],
    },
    Row {
        name: "framemin_ignored",
        owner: "BUNDLE-H1",
        dets: &[d("tr_core", "h1_frame_side_thresholds")],
    },
    Row {
        name: "sidefwd_off",
        owner: "BUNDLE-H1",
        dets: &[d("tr_loop", "h1_forwarding_runs_on_a_stitched_trace")],
    },
    Row {
        name: "end_exit_folded",
        owner: "BUNDLE-H1",
        dets: &[d("tr_loop", "h1_forwarding_runs_on_a_stitched_trace")],
    },
    Row {
        name: "g2_ccalls_no_hoist",
        owner: "BUNDLE-G2",
        dets: &[d("tr_record_calls", "g2_ccalls_guard_is_hoisted")],
    },
    Row {
        name: "rec_inner_first_stale",
        owner: "P-M4",
        dets: &[dl("tr_core", "pm4_recursion_entry_counters")],
    },
    Row {
        name: "recnat_default_ignored",
        owner: "P-M4",
        dets: &[dl("tr_policy", "pm4_process_default_recnat")],
    },
    Row {
        name: "tbl_move_meta_skip",
        owner: "N2",
        dets: &[d("tr_tbl_move", "bulk_move_honours_metamethods")],
    },
    Row {
        name: "relaxstr_any_use",
        owner: "N5",
        dets: &[d("tr_core", "string_variant_programs_run_on_traces")],
    },
    Row {
        name: "uvslot_guard_skip",
        owner: "N1",
        dets: &[d("tr_core", "upvalue_slot_alias_programs")],
    },
    Row {
        name: "uvslot_off_by_one",
        owner: "N1",
        dets: &[d("tr_core", "upvalue_slot_alias_programs")],
    },
    Row {
        name: "uvslot_as_cell",
        owner: "N1",
        dets: &[d("tr_core", "upvalue_slot_alias_programs")],
    },
    Row {
        name: "uvslot_store_skip",
        owner: "N1",
        dets: &[d("tr_core", "upvalue_slot_alias_programs")],
    },
    Row {
        name: "hrefv_chain_stops_early",
        owner: "N6",
        dets: &[d("tr_core", "dynamic_key_loops_do_not_exit_per_key")],
    },
    Row {
        name: "hrefv_mask_off_by_one",
        owner: "N6",
        dets: &[d("tr_core", "dynamic_key_loops_do_not_exit_per_key")],
    },
    Row {
        name: "alias_hrefv_as_no",
        owner: "N6",
        dets: &[d("tr_core", "dynamic_key_programs")],
    },
    Row {
        name: "alias_hrefv_key_as_must",
        owner: "N6",
        dets: &[d("tr_core", "dynamic_key_programs")],
    },
    Row {
        name: "hrefv_meta_skip",
        owner: "N6",
        dets: &[d("tr_core", "dynamic_key_programs")],
    },
    // ---- N7: ipairs(t) / pairs(t) calls, TFORPREP, the end of a traversal ----
    Row {
        name: "gfor_pairs_meta_skip",
        owner: "N7",
        dets: &[d("tr_core", "gfor_programs")],
    },
    Row {
        name: "gfor_wrong_iterator",
        owner: "N7",
        dets: &[d("tr_core", "gfor_programs")],
    },
    Row {
        name: "gfor_result_count",
        owner: "N7",
        dets: &[d("tr_core", "gfor_programs")],
    },
    Row {
        name: "gfor_ipairs_start_one",
        owner: "N7",
        dets: &[d("tr_core", "gfor_programs")],
    },
    Row {
        name: "gfor_end_meta_skip",
        owner: "N7",
        dets: &[d("tr_core", "gfor_programs")],
    },
    Row {
        name: "gfor_end_guard_skip",
        owner: "N7",
        dets: &[d("tr_core", "gfor_programs")],
    },
    Row {
        name: "gfor_end_always",
        owner: "N7",
        dets: &[d("tr_core", "gfor_programs")],
    },
    Row {
        name: "tforprep_no_swap",
        owner: "N7",
        dets: &[d("tr_core", "gfor_programs")],
    },
    Row {
        name: "tnext_key_site_type",
        owner: "N7",
        dets: &[d("tr_core", "gfor_nest_stays_in_traces")],
    },
    Row {
        name: "mm_flag_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_ctx_off",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_ncalls_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_follower_free",
        owner: "N3",
        dets: &[ol("tr_core", "mm_count_identity")],
    },
    Row {
        name: "mm_result_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_result_slot_off",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_mt_null_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_tm_typecheck_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_callee_guard_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_num_mt_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_absent_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_ccalls_skip",
        owner: "N3",
        dets: &[d("tr_record", "mm_calls_record_their_guards")],
    },
    Row {
        name: "mm_cond_inverted",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_eq_raw_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_eq_absent_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_index_range_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_index_dummy_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_newindex_absent_skip",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "mm_call_shift_off",
        owner: "N3",
        dets: &[d("tr_core", "mm_programs")],
    },
    Row {
        name: "rawget_str_absent_skip",
        owner: "N",
        dets: &[d("tr_core", "mm_programs"), d("tr_core", "rawfn_programs")],
    },
    Row {
        name: "setmt_protect_skip",
        owner: "N3b",
        dets: &[d("tr_core", "setmt_programs")],
    },
    Row {
        name: "setmt_gc_skip",
        owner: "N3b",
        dets: &[d("tr_core", "setmt_programs")],
    },
    Row {
        name: "setmt_barrier_skip",
        owner: "N3b",
        dets: &[d("tr_core", "setmt_programs")],
    },
    Row {
        name: "setmt_result_mt",
        owner: "N3b",
        dets: &[d("tr_core", "setmt_programs")],
    },
    Row {
        name: "setmt_model_skip",
        owner: "N3b",
        dets: &[d("tr_core", "setmt_programs")],
    },
    Row {
        name: "alloc_shallow_impure",
        owner: "N3b",
        dets: &[d("tr_record", "setmt_in_a_metamethod_records_with_a_shallow_allocation_exit")],
    },
    Row {
        name: "tailfast_args_skip",
        owner: "R1",
        dets: &[d("tr_core", "r1_tail_and_call_loops")],
    },
    Row {
        name: "tailfast_copy_short",
        owner: "R1",
        dets: &[d("tr_core", "r1_tail_and_call_loops")],
    },
    Row {
        name: "tailfast_status_skip",
        owner: "R1",
        dets: &[d("tr_core", "r1_tail_and_call_loops")],
    },
    Row {
        name: "nr_key_skip",
        owner: "A1",
        dets: &[d("tr_core", "a1_inline_newref")],
    },
    Row {
        name: "nr_next_skip",
        owner: "A1",
        dets: &[d("tr_core", "a1_inline_newref")],
    },
    Row {
        name: "nr_flags_skip",
        owner: "A1",
        dets: &[d("tr_core", "a1_inline_newref")],
    },
    Row {
        name: "smi_gcbit_skip",
        owner: "A1",
        dets: &[d("tr_core", "setmt_programs")],
    },
    Row {
        name: "smi_black_skip",
        owner: "A1",
        dets: &[d("tr_core", "setmt_black_barrier_programs")],
    },
    Row {
        name: "smi_old_skip",
        owner: "A1",
        dets: &[d("tr_core", "setmt_programs")],
    },
    Row {
        name: "tlen_search54_bound_skip",
        owner: "C63",
        dets: &[d("tr_core", "len54_search_program")],
    },
    Row {
        name: "tlen_inline_prev_skip",
        owner: "A2",
        dets: &[d("tr_core", "tlen_inline_programs")],
    },
    Row {
        name: "tlen_inline_next_skip",
        owner: "A2",
        dets: &[d("tr_core", "tlen_inline_programs")],
    },
    Row {
        name: "tlen_inline_dummy_skip",
        owner: "A2",
        dets: &[d("tr_core", "tlen_inline_programs")],
    },
    Row {
        name: "tlen_inline_mt_skip",
        owner: "A2",
        dets: &[d("tr_core", "tlen_inline_programs")],
    },
    Row {
        name: "tlen_inline_hint_skip",
        owner: "A2",
        dets: &[d("tr_core", "tlen_inline_programs")],
    },
    Row {
        name: "tlen_inline_zero_bound_skip",
        owner: "A2",
        dets: &[d("tr_core", "tlen_inline_programs")],
    },
    Row {
        name: "frame_side_never",
        owner: "S1",
        dets: &[d("tr_core", "s1_frame_side_programs")],
    },
    Row {
        name: "frame_cell_no_test",
        owner: "S1",
        dets: &[d("tr_core", "s1_frame_side_programs")],
    },
    Row {
        name: "frame_cell_unwind_skip",
        owner: "S1",
        dets: &[d("tr_core", "s1_frame_side_programs")],
    },
    Row {
        name: "fside_rem_root",
        owner: "S1",
        dets: &[ol("tr_core", "instruction_count_identity")],
    },
    Row {
        name: "fside_room_ignored",
        owner: "S1",
        // (Y4: `r2_side_room` has a frameful side trace (inside the inlined `B:step` frame) whose extent (the 60-register `wide`) is far above its
        // parent's, run right after `collectgarbage()` shrank the stack; without the install-time check there is no start check either and the
        // trace writes past the stack: heap corruption, the child aborts. `s1_frame_side_programs` has no such trace.)
        dets: &[d("tr_core", "r2_side_room_programs")],
    },
    Row {
        name: "fside_call_pc_off",
        owner: "S1",
        dets: &[d("tr_core", "s1_frame_side_programs")],
    },
    Row {
        name: "fside_nresults_off",
        owner: "S1",
        dets: &[d("tr_core", "s1_frame_side_programs")],
    },
    Row {
        name: "fside_tail_dropped",
        owner: "S1",
        dets: &[d("tr_core", "s1_frame_side_programs")],
    },
    Row {
        name: "fside_mm_plain",
        owner: "S1",
        dets: &[d("tr_core", "s1_frame_side_programs")],
    },
    Row {
        name: "fside_frames_dropped",
        owner: "S1",
        dets: &[d("tr_core", "s1_frame_side_programs")],
    },
    Row {
        name: "fmat_savedpc_caller_off",
        owner: "H2",
        dets: &[d("tr_exit", "fmat_ops_equal_restore")],
    },
    Row {
        name: "fmat_top_off_by_one",
        owner: "H2",
        dets: &[d("tr_exit", "fmat_ops_equal_restore")],
    },
    Row {
        name: "fmat_nresults_off",
        owner: "H2",
        dets: &[d("tr_exit", "fmat_ops_equal_restore")],
    },
    Row {
        name: "fmat_tail_flag_skip",
        owner: "H2",
        dets: &[d("tr_exit", "fmat_ops_equal_restore")],
    },
    Row {
        name: "fmat_trap_skip",
        owner: "H2",
        dets: &[d("tr_exit", "fmat_ops_equal_restore")],
    },
    Row {
        name: "fmat_th_top_skip",
        owner: "H2",
        dets: &[d("tr_exit", "fmat_ops_equal_restore")],
    },
    Row {
        name: "fmat_mask_skip",
        owner: "H2",
        dets: &[d("tr_core", "h1_towers_frame_sides")],
    },
    Row {
        name: "black_exit_report",
        owner: "H3",
        dets: &[d("tr_core", "h3_black_exits_not_reported")],
    },
    Row {
        name: "sink_demote_ignored",
        owner: "J1",
        dets: &[d("tr_core", "sinkroot_programs")],
    },
    Row {
        name: "hrefk_key64_hi",
        owner: "H3",
        dets: &[d("tr_asm", "random_traces_cover_the_hash_ops"), dl("tr_core", "mutant_probe_live_programs")],
    },
    Row {
        name: "tailfast_close_skip",
        owner: "M1",
        dets: &[d("tr_core", "m1_interp_shapes")],
    },
    Row {
        name: "side_stitch_never",
        owner: "M1",
        dets: &[d("tr_core", "m1_interp_shapes")],
    },
    Row {
        name: "aload_nil_skip",
        owner: "M1",
        dets: &[d("tr_core", "m1_interp_shapes")],
    },
    Row {
        name: "depth_stitch_never",
        owner: "M1",
        dets: &[d("tr_core", "m1_interp_shapes")],
    },
    Row {
        name: "f1_pow_any",
        owner: "F1",
        dets: &[d("tr_core", "f1_programs")],
    },
    Row {
        name: "f1_minmax_order",
        owner: "F1",
        dets: &[d("tr_core", "f1_programs")],
    },
    Row {
        name: "f1_strlen_off",
        owner: "F1",
        dets: &[d("tr_core", "f1_programs")],
    },
    Row {
        name: "f1_sin_cos_swap",
        owner: "F1",
        dets: &[d("tr_core", "f1_programs")],
    },
    Row {
        name: "f1_ceil_as_floor",
        owner: "F1",
        dets: &[d("tr_core", "f1_programs")],
    },
    Row {
        name: "rec_ret_wanted_unchecked",
        owner: "R2",
        dets: &[d("tr_core", "r2_recursion_programs")],
    },
    Row {
        name: "rec_ret_top_off",
        owner: "R2",
        dets: &[d("tr_core", "r2_recursion_programs")],
    },
    Row {
        name: "rec_ret_cframe_skip",
        owner: "R2",
        dets: &[d("tr_core", "r2_recursion_programs")],
    },
    Row {
        name: "rec_ret_regs_unsaved",
        owner: "BUNDLE-E",
        dets: &[d("tr_core", "be_native_return_guards_keep_registers")],
    },
    Row {
        name: "rec_loop_end_guard_skip",
        owner: "R2",
        dets: &[d("tr_core", "r2_recursion_programs")],
    },
    Row {
        name: "side_room_check_skip",
        owner: "R2",
        dets: &[d("tr_core", "r2_side_room_programs")],
    },
    Row {
        name: "side_room_meta_full",
        owner: "R2",
        dets: &[d("tr_core", "r2_side_room_programs")],
    },
    Row {
        name: "nilstore_newindex_skip",
        owner: "R2",
        dets: &[d("tr_core", "r2_nilstore_programs")],
    },
    Row {
        name: "nilstore_meta_name_ok",
        owner: "R2",
        dets: &[d("tr_core", "r2_nilstore_programs")],
    },
    Row {
        name: "r2_default_ignored",
        owner: "R2",
        dets: &[d("tr_policy", "r2_process_defaults")],
    },
    Row {
        name: "b2arr_no_not",
        owner: "B2",
        dets: &[d("tr_core", "b2_programs")],
    },
    Row {
        name: "b2arr_off8",
        owner: "B2",
        dets: &[d("tr_core", "b2_programs")],
    },
    Row {
        name: "b2mt_store",
        owner: "B2",
        dets: &[d("tr_core", "b2_programs")],
    },
    Row {
        name: "b2tag_alias_keep",
        owner: "B2",
        dets: &[d("tr_core", "b2_programs")],
    },
    Row {
        name: "b2hk_lea_off",
        owner: "B2",
        dets: &[d("tr_core", "b2_programs")],
    },
    Row {
        name: "strcmp_lt_as_le",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "strcmpfast_le_as_lt",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "strord_le_as_lt",
        owner: "174AI",
        dets: &[d("tr_core", "z174_strord_programs")],
    },
    Row {
        name: "strcmp_guard_skip",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "getmt_null_skip",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "getmt_protected_skip",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "assert_extra_dropped",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "rawset_tbar_skip",
        owner: "F2",
        dets: &[d("tr_record", "f2_ops_record_their_guards")],
    },
    Row {
        name: "rawset_result_nil",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs"), d("tr_core", "rawfn_programs")],
    },
    Row {
        name: "byte_inline_off_by_one",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "byte_inline_len_skip",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "byte_range_guard_skip",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "byte_range_count_off",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "pureb_len_guard_skip",
        owner: "S59",
        dets: &[d("tr_core", "s59_byte_opencall_programs")],
    },
    Row {
        name: "bytenopush_lose_last",
        owner: "163V",
        dets: &[d("tr_core", "v163_byte_programs")],
    },
    Row {
        name: "byteunb_lib_only",
        owner: "163V",
        dets: &[d("tr_core", "v163_byte_programs")],
    },
    Row {
        name: "libnopush_lose_res",
        owner: "167Z",
        dets: &[d("tr_core", "z167_libpush_programs")],
    },
    Row {
        name: "prunenil_lazy_skip",
        owner: "167Z",
        dets: &[d("tr_core", "z167_libpush_programs")],
    },
    Row {
        name: "modk_guard_off",
        owner: "171AF",
        dets: &[d("tr_core", "z171_modk_programs")],
    },
    Row {
        name: "modk_fmod_any_c",
        owner: "171AF",
        dets: &[d("tr_core", "z171_modk_programs")],
    },
    Row {
        name: "modk_fmod_nosign",
        owner: "171AF",
        dets: &[d("tr_core", "z171_modk_programs")],
    },
    Row {
        name: "modk_fmod_noguard",
        owner: "171AF",
        dets: &[d("tr_core", "z171_modk_programs")],
    },
    Row {
        name: "modk_variant_ok",
        owner: "173AH",
        dets: &[d("tr_core", "z173_modk_variant_programs")],
    },
    Row {
        name: "modk_hot_keep",
        owner: "173AH",
        dets: &[d("tr_core", "z173_modk_variant_programs")],
    },
    Row {
        name: "entrytrim_ok_inc2",
        owner: "179AN",
        dets: &[d("tr_asm", "hand_entry_ok_saturates_instead_of_wrapping")],
    },
    Row {
        name: "entrytrim_direct_with_bias",
        owner: "179AN",
        dets: &[d("tr_core", "z179_entrytrim_programs")],
    },
    Row {
        name: "snaplive_never",
        owner: "184AS",
        dets: &[d("tr_core", "z184_snaplive_programs")],
    },
    Row {
        name: "snaplive_step_oframe_off",
        owner: "184AS",
        dets: &[d("tr_core", "z184_snaplive_programs")],
    },
    Row {
        name: "snaplive_all_dead",
        owner: "184AS",
        dets: &[d("tr_core", "z184_snaplive_programs")],
    },
    Row {
        name: "snaplive_nil_all",
        owner: "184AS",
        dets: &[d("tr_core", "z184_snaplive_programs")],
    },
    Row {
        name: "peelshare_nidx_leak",
        owner: "197BF",
        dets: &[d("tr_core", "z197_peel_retry_programs")],
    },
    Row {
        name: "peelshare_aidx_any",
        owner: "197BF",
        dets: &[d("tr_core", "z197_peel_retry_programs")],
    },
    Row {
        name: "peelabort_never",
        owner: "197BF",
        dets: &[d("tr_core", "z197_peel_retry_programs")],
    },
    Row {
        name: "peelabort_nidx_empty",
        owner: "197BF",
        dets: &[d("tr_core", "z197_peel_retry_programs")],
    },
    Row {
        name: "peelabort_one_more",
        owner: "197BF",
        dets: &[d("tr_core", "z197_peel_retry_programs")],
    },
    Row {
        name: "opencall_defs_low",
        owner: "S59",
        dets: &[d("tr_core", "s59_byte_opencall_programs")],
    },
    Row {
        name: "landfix_live_rewrite",
        owner: "S73",
        dets: &[d("tr_core", "s73_landfix_programs")],
    },
    Row {
        name: "oframe_root_top",
        owner: "S75",
        dets: &[d("tr_core", "s75_oframe_programs")],
    },
    Row {
        name: "oframe_floor_skip",
        owner: "S75",
        dets: &[d("tr_core", "s75_oframe_programs")],
    },
    Row {
        name: "retfuse_site_next",
        owner: "S75",
        dets: &[d("tr_core", "s75_oframe_programs")],
    },
    Row {
        name: "retfuse_root_as_nonroot",
        owner: "S75",
        dets: &[d("tr_core", "s75_oframe_programs")],
    },
    Row {
        name: "dynunroll_count_const",
        owner: "S75",
        dets: &[d("tr_core", "s75_dynunroll_programs")],
    },
    Row {
        name: "dynunroll_skip_unguarded",
        owner: "S75",
        dets: &[d("tr_core", "s75_dynunroll_programs")],
    },
    Row {
        name: "mfkeys_check_skip",
        owner: "S75",
        dets: &[d("tr_core", "s75_mfkeys_programs")],
    },
    Row {
        name: "mfshare_any_key",
        owner: "S75",
        dets: &[d("tr_core", "s75_mfkeys_programs")],
    },
    Row {
        name: "chainlive_args",
        owner: "S79",
        dets: &[d("tr_core", "s79_push_programs")],
    },
    Row {
        name: "rootproto_any_ref",
        owner: "S79",
        dets: &[d("tr_core", "s79_mfside_programs")],
    },
    Row {
        name: "selfst_any_value",
        owner: "S79",
        dets: &[d("tr_core", "s79_selfst_programs")],
    },
    Row {
        name: "fwdnil_any_type",
        owner: "S151",
        dets: &[d("tr_loop", "nil_store_is_forwarded_to_a_nil_load_only")],
    },
    Row {
        name: "dse_guard_ignored",
        owner: "S151",
        dets: &[d("tr_loop", "dead_stores_are_dropped_only_when_nothing_observes_them")],
    },
    Row {
        name: "dse_load_alias_ignored",
        owner: "S151",
        dets: &[d("tr_loop", "dead_stores_are_dropped_only_when_nothing_observes_them")],
    },
    Row {
        name: "dse_may_as_must",
        owner: "S151",
        dets: &[d("tr_loop", "dead_stores_are_dropped_only_when_nothing_observes_them")],
    },
    Row {
        name: "dse_guarded_store_kills",
        owner: "S151",
        dets: &[d("tr_loop", "dead_stores_are_dropped_only_when_nothing_observes_them")],
    },
    Row {
        name: "mfconst_check_skip",
        owner: "S79",
        dets: &[d("tr_core", "s79_mfside_programs")],
    },
    Row {
        name: "uvk_flush_skip",
        owner: "S77",
        dets: &[d("tr_core", "s77_uvk_programs")],
    },
    Row {
        name: "uvk_ident_skip",
        owner: "S77",
        dets: &[d("tr_core", "s77_uvk_programs")],
    },
    Row {
        name: "uvk_any_upvalue",
        owner: "S77",
        dets: &[d("tr_core", "s77_uvk_programs")],
    },
    Row {
        name: "uvk_dep_skip",
        owner: "S77",
        dets: &[d("tr_core", "s77_uvk_programs")],
    },
    Row {
        name: "flink_no_proof",
        owner: "S77",
        dets: &[d("tr_core", "s77_flink_programs")],
    },
    Row {
        name: "sloadhome_snap_named",
        owner: "S77",
        dets: &[d("tr_core", "s77_home_programs")],
    },
    Row {
        name: "sloadhome_slot_reused",
        owner: "S77",
        dets: &[d("tr_core", "s77_home_programs")],
    },
    Row {
        name: "sloadhome_carry_src",
        owner: "S77",
        dets: &[d("tr_core", "s77_home_programs")],
    },
    Row {
        name: "t1g_tflat_params_skip",
        owner: "S77",
        dets: &[d("tr_core", "s77_tflat_programs")],
    },
    Row {
        name: "t1g_tflat_top_short",
        owner: "S77",
        dets: &[d("tr_core", "s77_tflat_programs")],
    },
    Row {
        name: "retf_demote_recursive",
        owner: "S77",
        dets: &[d("tr_core", "s77_retf_demote_programs")],
    },
    Row {
        name: "polyhead_never",
        owner: "S77",
        dets: &[d("tr_policy", "s77_polyhead_rule")],
    },
    Row {
        name: "pfam_member_cell_stub",
        owner: "S82",
        dets: &[d("tr_core", "s82_pfam_programs")],
    },
    Row {
        name: "pfam_guard_free_entry",
        owner: "S82",
        dets: &[d("tr_core", "s82_pfam_programs")],
    },
    Row {
        name: "tmove_presize_holes",
        owner: "S59",
        dets: &[d("tr_tlib_fast", "tlib_fast_paths_match_reference")],
    },
    Row {
        name: "tpop_meta_skip",
        owner: "S59",
        dets: &[d("tr_tlib_fast", "tlib_fast_paths_match_reference")],
    },
    Row {
        name: "tconcat_sep_skip",
        owner: "181AP",
        dets: &[d("tr_tlib_fast", "tconcat_fast_matches_reference")],
    },
    Row {
        name: "tconcat_hole_skip",
        owner: "181AP",
        dets: &[d("tr_tlib_fast", "tconcat_fast_matches_reference")],
    },
    Row {
        name: "convzero_any",
        owner: "181AP",
        dets: &[d("tr_core", "z181_convzero_programs")],
    },
    Row {
        name: "gmplus_set_neg_skip",
        owner: "S6",
        dets: &[d("tr_gmplus", "gmplus_matches_reference")],
    },
    Row {
        name: "random_range_off",
        owner: "F2",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "c2cmp_swap",
        owner: "C2",
        dets: &[d("jit_table", "c2_tier1_compares")],
    },
    Row {
        name: "c2cmp_exit_skip",
        owner: "C2",
        dets: &[d("jit_table", "c2_tier1_compares")],
    },
    Row {
        name: "mmret_nc_skip",
        owner: "BUNDLE-B",
        dets: &[d("tr_core", "bb_cmpmm_programs")],
    },
    Row {
        name: "mmret_flag_false",
        owner: "BUNDLE-B",
        dets: &[d("tr_core", "bb_cmpmm_programs")],
    },
    Row {
        name: "mmcmp_savedpc_skip",
        owner: "BUNDLE-B",
        dets: &[d("tr_core", "bb_cmpmm_programs")],
    },
    Row {
        name: "c2setupval_barrier_skip",
        owner: "C2",
        dets: &[Det {
            bin: "jit_table",
            test: "c2_tier1_setupval",
            need: Need::Plain,
            env: &[("RUSTYNAIL_GC_STRESS", "2"), ("RUSTYNAIL_GC_VERIFY", "1")],
        }],
    },
    Row {
        name: "t3idx_nil_hit",
        owner: "T3",
        dets: &[d("tr_core", "t3_programs")],
    },
    Row {
        name: "t3idx_use_mt",
        owner: "T3",
        dets: &[d("tr_core", "t3_programs")],
    },
    Row {
        name: "habs_found_ignored",
        owner: "L",
        dets: &[d("tr_core", "dm_programs")],
    },
    Row {
        name: "strself_tag_skip",
        owner: "K",
        dets: &[d("tr_core", "k_strself_programs")],
    },
    Row {
        name: "strself_mt_skip",
        owner: "K",
        dets: &[d("tr_core", "k_strself_programs")],
    },
    Row {
        name: "strself_nil_hit",
        owner: "K",
        dets: &[d("tr_core", "k_strself_programs")],
    },
    Row {
        name: "t1i_type_ident_skip",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_lcf_ident_skip",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_floor_inexact",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_minmax_le",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_byte_lo_skip",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_abs_float_sign",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_select_count",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_rawlen_next_skip",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_sqrt_int_bits",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_type_index",
        owner: "T1I",
        dets: &[d("tr_core", "t1i_inline_programs")],
    },
    Row {
        name: "t1i_setmt_gc_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_setmt_programs")],
    },
    Row {
        name: "t1i_setmt_black_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_setmt_programs")],
    },
    Row {
        name: "t1i_setmt_old_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_setmt_programs")],
    },
    Row {
        name: "t1i_setmt_arg_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_setmt_programs")],
    },
    Row {
        name: "t1i_tail_count_extra",
        owner: "H2",
        dets: &[ol("tr_core", "instruction_count_identity")],
    },
    Row {
        name: "t1i_tail_mm_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_setmt_programs")],
    },
    Row {
        name: "newkey_black_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_newkey_programs")],
    },
    Row {
        name: "newkey_nil_value",
        owner: "H2",
        dets: &[d("tr_core", "h2_newkey_programs")],
    },
    Row {
        name: "newkey_nonempty_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_newkey_programs")],
    },
    Row {
        name: "newkey_mt_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_newkey_programs")],
    },
    Row {
        name: "newkey_flags_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_newkey_programs")],
    },
    Row {
        name: "newkey_layout_skip",
        owner: "H2",
        dets: &[d("tr_shape", "shape_tier1_newkey_clears_the_id")],
    },
    Row {
        name: "newkey_mainpos_off",
        owner: "H2",
        dets: &[d("tr_core", "h2_newkey_programs")],
    },
    Row {
        name: "newkey_dummy_skip",
        owner: "H2",
        dets: &[d("tr_core", "h2_newkey_programs")],
    },
    Row {
        name: "tailfast_dyn_count_short",
        owner: "H2",
        dets: &[d("tr_core", "h2_tail_programs")],
    },
    Row {
        name: "tailfast_dyn_top_high",
        owner: "H2",
        dets: &[d("tr_core", "h2_tail_programs")],
    },
    Row {
        name: "sinkfast_order_reversed",
        owner: "H5",
        dets: &[d("tr_core", "h5_sink_next_programs")],
    },
    Row {
        name: "sinkfast_flags_skip",
        owner: "H5",
        dets: &[d("tr_core", "h5_sink_next_programs")],
    },
    Row {
        name: "t3_default_ignored",
        owner: "T3",
        dets: &[d("tr_policy", "t3_process_default")],
    },
    Row {
        name: "ineff_cover_ignored",
        owner: "P2",
        dets: &[d("tr_core", "p2_scheduler_tree_is_kept")],
    },
    Row {
        name: "typesides_ignored",
        owner: "P2",
        dets: &[d("tr_core", "p2_type_guard_exits_get_side_traces")],
    },
    Row {
        name: "ineff_hop_never",
        owner: "P2",
        dets: &[d("tr_determinism", "default_policy_reads_no_clock_and_repeats")],
    },
    Row {
        name: "hop_top_ignored",
        owner: "P",
        dets: &[d("tr_determinism", "default_policy_reads_no_clock_and_repeats")],
    },
    Row {
        name: "ineff_persist_never",
        owner: "P2",
        dets: &[d("tr_core", "p2_persistent_change_is_still_flushed")],
    },
    Row {
        name: "p2_default_ignored",
        owner: "P2",
        dets: &[d("tr_policy", "p2_process_default")],
    },
    Row {
        name: "tailhook_ignored",
        owner: "B1",
        dets: &[d("tr_core", "b1_tail_only_callee_is_compiled")],
    },
    Row {
        name: "hdrlib_never",
        owner: "B1",
        dets: &[d("tr_core", "b1_hdr_peels_length_loops")],
    },
    Row {
        name: "hdrlib_table_tlen",
        owner: "B1",
        dets: &[d("tr_loop", "hdrlib_classifies_lib_ops")],
    },
    Row {
        name: "hdrlib_setmt",
        owner: "B1",
        dets: &[d("tr_loop", "hdrlib_classifies_lib_ops")],
    },
    Row {
        name: "hdrlib_newref",
        owner: "B1",
        dets: &[d("tr_loop", "hdrlib_classifies_lib_ops")],
    },
    Row {
        name: "hdrlib_third_stale",
        owner: "B1",
        dets: &[d("tr_loop", "hdrlib_classifies_lib_ops")],
    },
    Row {
        name: "hdrlib_sub_always",
        owner: "HDRSUB",
        dets: &[d("tr_loop", "hdrlib_classifies_lib_ops"), d("tr_core", "hs_sub_peels_only_from_level_2")],
    },
    Row {
        name: "hdrlib_sub_phi_stale",
        owner: "HDRSUB",
        dets: &[d("tr_core", "hs_sub_ring_matrix")],
    },
    Row {
        name: "libsub_lean_args_swapped",
        owner: "HDRSUB",
        dets: &[d("tr_core", "hs_sub_ring_matrix")],
    },
    Row {
        name: "tonum_type_guard_skip",
        owner: "BUNDLE-A",
        dets: &[d("tr_core", "ba_num_matrix")],
    },
    Row {
        name: "tonum_mode_ignored",
        owner: "BUNDLE-A",
        dets: &[d("tr_core", "ba_num_does_not_exit_on_numerals")],
    },
    Row {
        name: "next_ctl_nil",
        owner: "BUNDLE-A",
        dets: &[d("tr_core", "ba_next_matrix")],
    },
    Row {
        name: "find_specials_skip",
        owner: "BUNDLE-A",
        dets: &[d("tr_class_a_pb", "lib_find_follows_the_library"), d("tr_core", "ba_find_matrix")],
    },
    Row {
        name: "find_end_off",
        owner: "BUNDLE-A",
        dets: &[d("tr_core", "ba_find_matrix")],
    },
    Row {
        name: "find_init_neg_skip",
        owner: "BUNDLE-A",
        dets: &[d("tr_class_a_pb", "lib_find_follows_the_library"), d("tr_core", "ba_find_matrix")],
    },
    Row {
        name: "find_outcome_guard_skip",
        owner: "BUNDLE-A",
        dets: &[d("tr_core", "ba_find_matrix")],
    },
    Row {
        name: "tfmt_kind_skip",
        owner: "BUNDLE-C",
        dets: &[d("tr_class_a_pb", "lib_fmt_follows_the_library"), d("tr_core", "tc_fmt_matrix")],
    },
    Row {
        name: "tfmt_fmt_guard_skip",
        owner: "BUNDLE-C",
        dets: &[d("tr_core", "tc_fmt_matrix")],
    },
    Row {
        name: "tfmt_args_swap",
        owner: "BUNDLE-C",
        dets: &[d("tr_class_a_pb", "lib_fmt_follows_the_library"), d("tr_core", "tc_fmt_matrix")],
    },
    Row {
        name: "tfmt_stash_stale",
        owner: "BUNDLE-C",
        dets: &[d("tr_class_a_pb", "lib_fmt_follows_the_library")],
    },
    Row {
        name: "next_callee_guard_skip",
        owner: "BUNDLE-A",
        dets: &[d("tr_record", "ba_ops_record_their_guards"), d("tr_core", "ba_next_matrix")],
    },
    Row {
        name: "wgate_full_rearm",
        owner: "B1",
        dets: &[d("tr_core", "b1_wgate_keeps_the_formation_order")],
    },
    Row {
        name: "b1_default_ignored",
        owner: "B1",
        dets: &[d("tr_policy", "b1_process_defaults")],
    },
    Row {
        name: "nopay_all_types",
        owner: "B4",
        dets: &[d("tr_core", "b4_programs")],
    },
    Row {
        name: "divmagic_no_sign",
        owner: "B4",
        dets: &[d("tr_core", "b4_div_programs")],
    },
    Row {
        name: "divmagic_shift_off",
        owner: "B4",
        dets: &[d("tr_core", "b4_div_programs")],
    },
    Row {
        name: "hkfuse_tag_skip",
        owner: "B4",
        dets: &[d("tr_core", "b4_hk_programs")],
    },
    Row {
        name: "hkfuse_split_never",
        owner: "J1",
        dets: &[d("tr_asm", "hand_fused_hrefk_hload_keeps_both_exits"), d("tr_core", "j1_hkfuse_fires")],
    },
    Row {
        name: "hkfuse_cold_swap",
        owner: "J1",
        dets: &[d("tr_asm", "hand_fused_hrefk_hload_keeps_both_exits")],
    },
    Row {
        name: "hkfuse_state_skip",
        owner: "J1",
        dets: &[d("tr_asm", "hand_fused_hrefk_hload_needs_one_state")],
    },
    Row {
        name: "hmiss_key64_hi",
        owner: "J1",
        dets: &[d("tr_asm", "hand_fused_hrefk_hload_keeps_both_exits")],
    },
    Row {
        name: "eqref_proto64_hi",
        owner: "J1",
        dets: &[d("tr_asm", "hand_eqref_proto_and_builtin_forms")],
    },
    Row {
        name: "sinkstub_never",
        owner: "J1",
        dets: &[d("tr_asm", "hand_sunk_exit_stub_calls_the_materialising_helper"), d("tr_core", "j1_sinkstub_programs")],
    },
    Row {
        name: "sinkstub_save_skip",
        owner: "J1",
        dets: &[d("tr_asm", "hand_sunk_exit_stub_calls_the_materialising_helper"), d("tr_core", "j1_sinkstub_programs")],
    },
    Row {
        name: "sinkstub_err_ignored",
        owner: "J1",
        dets: &[d("tr_asm", "hand_sunk_exit_stub_calls_the_materialising_helper"), d("tr_core", "j1_sinkstub_alloc_failure_raises_memory_error")],
    },
    Row {
        name: "sinkstub_frames_never",
        owner: "J1",
        dets: &[d("tr_core", "j1_sinkstub_programs")],
    },
    Row {
        name: "b5_default_ignored",
        owner: "B5",
        dets: &[d("tr_policy", "b5_process_defaults")],
    },
    Row {
        name: "sinkmt_never",
        owner: "B5",
        dets: &[d("tr_core", "b5_sink_counts")],
    },
    Row {
        name: "sinkmt_gc_guard_skip",
        owner: "B5",
        dets: &[d("tr_core", "b5_sink_programs")],
    },
    Row {
        name: "sinkmt_no_mt_materialise",
        owner: "B5",
        dets: &[d("tr_core", "b5_sink_programs")],
    },
    Row {
        name: "sinkside_dead_all",
        owner: "B5",
        dets: &[d("tr_core", "b5_sink_programs")],
    },
    Row {
        name: "sunkframe_cell_nomat",
        owner: "SINK-F",
        dets: &[d("tr_core", "sinkf_side_programs")],
    },
    Row {
        name: "sinkroot_never",
        owner: "SINK-R",
        dets: &[d("tr_core", "sinkroot_programs")],
    },
    Row {
        name: "sinkroot_default_ignored",
        owner: "SINK-R",
        dets: &[d("tr_policy", "sinkroot_process_defaults")],
    },
    Row {
        name: "bb_default_ignored",
        owner: "BB",
        dets: &[d("tr_policy", "bb_process_defaults")],
    },
    Row {
        name: "nilset_flags_skip",
        owner: "BB",
        dets: &[d("tr_core", "bb_tset_programs")],
    },
    Row {
        name: "nilset_mt_skip",
        owner: "BB",
        dets: &[d("tr_core", "bb_tset_programs")],
    },
    Row {
        name: "nilset_barrier_skip",
        owner: "BB",
        dets: &[d("tr_core", "bb_tset_programs")],
    },
    Row {
        name: "nilset_arr_mt_skip",
        owner: "BB",
        dets: &[d("tr_core", "bb_tset_programs")],
    },
    Row {
        name: "tset_str_tag_skip",
        owner: "BB",
        dets: &[d("tr_core", "bb_tset_programs")],
    },
    Row {
        name: "tset_int_key_unchecked",
        owner: "BB",
        dets: &[d("tr_core", "bb_tset_programs")],
    },
    Row {
        name: "tget_nil_hit",
        owner: "G1",
        dets: &[d("tr_core", "bb_tset_programs")],
    },
    Row {
        name: "tget_tag_skip",
        owner: "G1",
        dets: &[d("tr_core", "bb_tset_programs")],
    },
    Row {
        name: "g1fmt_fmt_guard_skip",
        owner: "G1",
        dets: &[d("tr_core", "g1_programs")],
    },
    Row {
        name: "g1fmt_result_fmt",
        owner: "G1",
        dets: &[d("tr_core", "g1_programs")],
    },
    Row {
        name: "streq_inline_len_diff_eq",
        owner: "G1",
        dets: &[d("tr_core", "g1_programs")],
    },
    Row {
        name: "streq_inline_tail_ne_eq",
        owner: "G1",
        dets: &[d("tr_core", "g1_programs")],
    },
    Row {
        name: "streq_inline_tail_eq",
        owner: "G1",
        dets: &[d("tr_core", "g1_programs")],
    },
    Row {
        name: "deep_never",
        owner: "J2",
        dets: &[d("tr_core", "j2_deep_programs")],
    },
    Row {
        name: "deep_every_time",
        owner: "J2",
        dets: &[d("tr_policy", "j2_deep_site_state"), dl("tr_core", "j2_deep_programs")],
    },
    Row {
        name: "deep_limits_ignored",
        owner: "J2",
        dets: &[d("tr_core", "j2_deep_programs")],
    },
    Row {
        name: "deep_ins_unbounded",
        owner: "J2",
        dets: &[d("tr_core", "j2_deep_programs")],
    },
    Row {
        name: "deep_default_ignored",
        owner: "J2",
        dets: &[d("tr_policy", "j2_process_defaults")],
    },
    Row {
        name: "deep_hop_rule_kept",
        owner: "J2",
        dets: &[d("tr_policy", "j2_deep_site_state")],
    },
    // BUNDLE-M
    Row {
        name: "dynmask_mask_off_by_one",
        owner: "DYNMASK",
        dets: &[d("tr_core", "dm_programs"), d("tr_core", "dm_growth_exits_are_bounded")],
    },
    Row {
        name: "dynmask_cse_merge",
        owner: "DYNMASK",
        dets: &[d("tr_core", "dm_programs")],
    },
    Row {
        name: "dynmask_nil_store",
        owner: "DYNMASK",
        dets: &[d("tr_core", "dm_programs")],
    },
    Row {
        name: "dynmask_nil_meta_skip",
        owner: "DYNMASK",
        dets: &[d("tr_core", "dm_programs")],
    },
    Row {
        name: "nr_img_record_skip",
        owner: "M",
        dets: &[d("tr_record", "m_lockstep_off_records_the_same_ir")],
    },
    Row {
        name: "light_charge_skip",
        owner: "M",
        dets: &[d("tr_record", "m_charge_with_lockstep_off")],
    },
    Row {
        name: "light_tnew_unregistered",
        owner: "M",
        dets: &[d("tr_record", "m_lockstep_off_records_the_same_ir")],
    },
    Row {
        name: "polyside_default_ignored",
        owner: "O",
        dets: &[dl("tr_policy", "o_polyside_process_default")],
    },
    Row {
        name: "polywait_ignored",
        owner: "O",
        dets: &[d("tr_core", "po_poly_programs")],
    },
    Row {
        name: "polyframes_ignored",
        owner: "O",
        dets: &[d("tr_core", "po_poly_programs")],
    },
    Row {
        name: "innerside_ignored",
        owner: "K4",
        dets: &[d("tr_core", "k4_innerside_programs")],
    },
    Row {
        name: "loopany_default_ignored",
        owner: "S",
        dets: &[dl("tr_policy", "s_loopany_process_default")],
    },
    Row {
        name: "loopany_guard_never",
        owner: "S",
        dets: &[d("tr_core", "s_loopany_guard_programs")],
    },
    Row {
        name: "laprune_flushes_root",
        owner: "P",
        dets: &[d("tr_core", "p_laprune_programs"), dl("tr_policy", "p_laprune_policy")],
    },
    Row {
        name: "laprune_never_flushes_sides",
        owner: "P",
        dets: &[d("tr_core", "p_laprune_programs")],
    },
    Row {
        name: "cispare_never",
        owner: "C36",
        dets: &[d("tr_core", "c36_cispare_programs")],
    },
    Row {
        name: "cispare_flush_anyway",
        owner: "C36",
        dets: &[d("tr_core", "c36_cispare_programs")],
    },
    Row {
        name: "rootci_never",
        owner: "K4",
        dets: &[d("tr_core", "c36_cispare_programs")],
    },
    Row {
        name: "rootci_short",
        owner: "K4",
        dets: &[d("tr_core", "c36_cispare_programs")],
    },
    Row {
        name: "recci_never",
        owner: "CP1",
        dets: &[d("tr_core", "cp1_leaf_programs")],
    },
    Row {
        name: "recci_short",
        owner: "CP1",
        dets: &[d("tr_core", "cp1_leaf_programs")],
    },
    Row {
        name: "recci_lazy_stale",
        owner: "CP1L",
        dets: &[d("tr_core", "cp1_lazy_programs")],
    },
    Row {
        name: "retf_lazy_caller_ok",
        owner: "CP1L",
        dets: &[d("tr_core", "twins_always_and_on")],
    },
    Row {
        name: "side_nroom_skip",
        owner: "CP2",
        dets: &[d("tr_core", "cp2_side_room_programs")],
    },
    Row {
        name: "dom_never",
        owner: "C36",
        dets: &[d("tr_core", "c36_dom_programs"), dl("tr_policy", "c36_policy")],
    },
    Row {
        name: "dom_repeats",
        owner: "C36",
        dets: &[dl("tr_policy", "c36_policy")],
    },
    Row {
        name: "second_retry_never",
        owner: "C36",
        dets: &[dl("tr_policy", "c36_policy")],
    },
    Row {
        name: "second_retry_repeats",
        owner: "C36",
        dets: &[dl("tr_policy", "c36_policy")],
    },
    Row {
        name: "second_identical_never",
        owner: "C36",
        dets: &[dl("tr_policy", "c36_policy")],
    },
    Row {
        name: "second_identical_repeats",
        owner: "C36",
        dets: &[dl("tr_policy", "c36_policy")],
    },
    Row {
        name: "chain_never",
        owner: "P3",
        dets: &[dl("tr_core", "p3_chain_programs"), dl("tr_policy", "p3_policy")],
    },
    Row {
        name: "chain_unbounded",
        owner: "P3",
        dets: &[dl("tr_policy", "p3_policy")],
    },
    Row {
        name: "chain_pass_ignored",
        owner: "P3",
        dets: &[dl("tr_policy", "p3_policy")],
    },
    Row {
        name: "chain_gain_ignored",
        owner: "P3",
        dets: &[dl("tr_core", "p3_chain_programs"), dl("tr_policy", "p3_policy")],
    },
    Row {
        name: "sidereplace_never",
        owner: "155H",
        dets: &[dl("tr_core", "s155_sidereplace_programs"), dl("tr_policy", "s155_policy")],
    },
    Row {
        name: "sidereplace_unbounded",
        owner: "155H",
        dets: &[dl("tr_policy", "s155_policy"), dl("tr_core", "s155_sidereplace_programs")],
    },
    Row {
        name: "sidereplace_sample_ignored",
        owner: "155H",
        dets: &[dl("tr_policy", "s155_policy")],
    },
    Row {
        name: "sidereplace_rate_ignored",
        owner: "155H",
        dets: &[dl("tr_policy", "s155_policy")],
    },
    Row {
        name: "sidereplace_last_exit_judged",
        owner: "155H",
        dets: &[dl("tr_policy", "s155_policy")],
    },
    Row {
        name: "sidereplace_side_parents",
        owner: "155H",
        dets: &[dl("tr_policy", "s155_policy")],
    },
    Row {
        name: "sidereplace_recursive",
        owner: "155H",
        dets: &[dl("tr_policy", "s155_policy")],
    },
    Row {
        name: "snapwaste_never",
        owner: "160R",
        dets: &[dl("tr_policy", "s160_policy"), dl("tr_core", "s160_programs")],
    },
    Row {
        name: "snapwaste_at_cap",
        owner: "160R",
        dets: &[dl("tr_policy", "s160_policy")],
    },
    Row {
        name: "snapwaste_side_capped",
        owner: "160R",
        dets: &[dl("tr_policy", "s160_policy")],
    },
    Row {
        name: "snapneg_cap_ignored",
        owner: "160R",
        dets: &[dl("tr_policy", "s160_policy")],
    },
    Row {
        name: "snapneg_floor_ignored",
        owner: "160R",
        dets: &[dl("tr_policy", "s160_policy")],
    },
    Row {
        name: "snapneg_refuse_never",
        owner: "160R",
        dets: &[dl("tr_policy", "s160_policy"), dl("tr_core", "s160_programs")],
    },
    Row {
        name: "snapneg_note_lost",
        owner: "160R",
        dets: &[dl("tr_core", "s160_programs")],
    },
    Row {
        name: "sidedefer_never",
        owner: "160R",
        dets: &[dl("tr_policy", "s160_policy"), dl("tr_core", "s160_programs")],
    },
    Row {
        name: "sidedefer_count_ignored",
        owner: "160R",
        dets: &[dl("tr_policy", "s160_policy"), dl("tr_core", "s160_programs")],
    },
    Row {
        name: "sidedefer_prelude_deferred",
        owner: "160R",
        dets: &[dl("tr_core", "s160_programs")],
    },
    Row {
        name: "recfast_fresh_hload_newref",
        owner: "204BM",
        dets: &[dl("tr_core", "s204_recfast_handlers")],
    },
    Row {
        name: "recfast_fresh_hload_any",
        owner: "204BM",
        dets: &[dl("tr_core", "s204_recfast_handlers")],
    },
    Row {
        name: "recfast_gf_touch_skip",
        owner: "204BM",
        dets: &[dl("tr_core", "s204_recfast_handlers")],
    },
    Row {
        name: "doomed_cont_never",
        owner: "169AC",
        dets: &[dl("tr_policy", "s169_policy"), dl("tr_core", "s169_programs")],
    },
    Row {
        name: "doomed_side_never",
        owner: "169AC",
        dets: &[dl("tr_policy", "s169_policy")],
    },
    Row {
        name: "doomed_side_quarter",
        owner: "169AC",
        dets: &[dl("tr_policy", "s169_policy")],
    },
    Row {
        name: "doomed_fn_never",
        owner: "169AC",
        dets: &[dl("tr_policy", "s169_policy")],
    },
    Row {
        name: "doomed_fn_early",
        owner: "169AC",
        dets: &[dl("tr_policy", "s169_policy")],
    },
    Row {
        name: "doomed_fn_straight_ignored",
        owner: "169AC",
        dets: &[dl("tr_policy", "s169_policy")],
    },
    Row {
        name: "chain_stub_never",
        owner: "P3",
        dets: &[dl("tr_core", "p3_chain_programs")],
    },
    Row {
        name: "chain_stub_no_test",
        owner: "P3",
        dets: &[dl("tr_core", "p3_chain_programs")],
    },
    Row {
        name: "chain_no_rebase",
        owner: "P3",
        dets: &[dl("tr_core", "p3_chain_programs")],
    },
    Row {
        name: "chaindepth_ignored",
        owner: "BUNDLE-G",
        dets: &[dl("tr_core", "bg_chaindepth_programs"), dl("tr_policy", "bg_policy")],
    },
    Row {
        name: "chaindepth_cover_ignored",
        owner: "BUNDLE-G",
        dets: &[dl("tr_core", "bg_chaindepth_programs"), dl("tr_policy", "bg_policy")],
    },
    Row {
        name: "ncallee_never",
        owner: "P3",
        dets: &[dl("tr_core", "p3_fdisp_programs"), dl("tr_policy", "p3_policy")],
    },
    Row {
        name: "ncallee_without_entry_guard",
        owner: "P3",
        dets: &[dl("tr_policy", "p3_policy")],
    },
    Row {
        name: "budget_refund_skip",
        owner: "P2",
        dets: &[d("tr_asm", "hand_budget_sub_refunds_on_exit")],
    },
    Row {
        name: "budget_refund_short",
        owner: "P2",
        dets: &[d("tr_asm", "hand_budget_sub_refunds_on_exit")],
    },
    Row {
        name: "poll_r15_disp_off",
        owner: "P2",
        dets: &[d("tr_asm", "hand_poll_from_r15")],
    },
    Row {
        name: "fpool_bits_off",
        owner: "P2",
        dets: &[dl("tr_core", "p2_loopdiet_programs")],
    },
    Row {
        name: "mul2_any_const",
        owner: "P2",
        dets: &[dl("tr_core", "p2_loopdiet_programs")],
    },
    Row {
        name: "loopdiet_default_ignored",
        owner: "P2",
        dets: &[d("tr_policy", "p2_loopdiet_process_defaults")],
    },
    Row {
        name: "xregs_no_reloadk",
        owner: "P2",
        dets: &[dl("tr_core", "p2_xregs_programs")],
    },
    Row {
        name: "xregs_rec_r14",
        owner: "P2",
        dets: &[dl("tr_core", "p2_xregs_programs")],
    },
    Row {
        name: "rearm_never",
        owner: "R1",
        dets: &[dl("tr_core", "r1_rearm_programs")],
    },
    Row {
        name: "rearm_warm_credit",
        owner: "R1",
        dets: &[dl("tr_core", "r1_rearm_programs")],
    },
    Row {
        name: "rearm_any_head",
        owner: "R1",
        dets: &[dl("tr_core", "r1_rearm_programs")],
    },
    Row {
        name: "rearm_tick_reset",
        owner: "R1",
        dets: &[dl("tr_core", "r1_rearm_programs")],
    },
    Row {
        name: "rearm_default_ignored",
        owner: "R1",
        dets: &[d("tr_policy", "r1_rearm_process_default")],
    },
    Row {
        name: "uvsep_no_guard",
        owner: "P2",
        dets: &[d("tr_loop", "uvsep_forwards_over_distinct_upvalue_stores"), dl("tr_core", "p2_uvsep_programs")],
    },
    Row {
        name: "uvsep_first_guard_only",
        owner: "P2",
        dets: &[d("tr_loop", "uvsep_forwards_over_distinct_upvalue_stores")],
    },
    Row {
        name: "tnext_inl_nonpos_skip",
        owner: "BUNDLE-M",
        dets: &[d("tr_core", "bm_next_programs")],
    },
    Row {
        name: "tnext_inl_arr_bound_skip",
        owner: "BUNDLE-M",
        dets: &[d("tr_core", "bm_next_programs")],
    },
    Row {
        name: "tnext_inl_array_end_skip",
        owner: "BUNDLE-M",
        dets: &[d("tr_core", "bm_next_programs")],
    },
    Row {
        name: "tnext_inl_key_tag_skip",
        owner: "BUNDLE-M",
        dets: &[d("tr_core", "bm_next_programs")],
    },
    Row {
        name: "tnext_inl_key_payload_skip",
        owner: "BUNDLE-M",
        dets: &[d("tr_core", "bm_next_programs")],
    },
    Row {
        name: "tnext_inl_node_empty_skip",
        owner: "BUNDLE-M",
        dets: &[d("tr_core", "bm_next_programs")],
    },
    Row {
        name: "tnext_inl_spill_skip",
        owner: "BUNDLE-M",
        dets: &[d("tr_core", "bm_next_programs")],
    },
    Row {
        name: "cloreuse_guard_skip",
        owner: "BUNDLE-L",
        dets: &[d("tr_core", "cloreuse_programs")],
    },
    Row {
        name: "randinl_empty_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_m1_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_lim_off",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_rot_off",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_s3_rot_off",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_commit_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_float_shift",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_retry_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_tag_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "randinl_restore_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "bn_random_programs")],
    },
    Row {
        name: "tconcat_mt_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_lib2_matrix")],
    },
    Row {
        name: "tconcat_last_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_lib2_matrix")],
    },
    Row {
        name: "tconcat_kind_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_lib2_matrix")],
    },
    Row {
        name: "tconcat_sep_drop",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_tcs_matrix")],
    },
    Row {
        name: "tconcat_sep_first",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_tcs_matrix")],
    },
    Row {
        name: "gsub_max_one",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_pat_matrix")],
    },
    Row {
        name: "gsub_kind_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_pat_matrix")],
    },
    Row {
        name: "gsub_unchanged_pat",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_pat_matrix")],
    },
    Row {
        name: "matchcap_first",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_pat_matrix")],
    },
    Row {
        name: "matchn_outcome_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_pat_matrix")],
    },
    Row {
        name: "findn_outcome_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_find_matrix")],
    },
    Row {
        name: "tfmt_float_as_int",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_lib2_matrix")],
    },
    Row {
        name: "charn_guard_skip",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "lc_lib2_matrix")],
    },
    Row {
        name: "cleanup_third_dead",
        owner: "P2",
        dets: &[d("tr_loop", "cleanup_renumbers_third_operands")],
    },
    Row {
        name: "cleanup_third_stale",
        owner: "P2",
        dets: &[d("tr_loop", "cleanup_renumbers_third_operands")],
    },
    Row {
        name: "inner_retry_never",
        owner: "C39",
        dets: &[d("tr_core", "c39_inner_programs"), dl("tr_policy", "c39_policy")],
    },
    Row {
        name: "inner_retry_unbounded",
        owner: "C39",
        dets: &[dl("tr_policy", "c39_policy")],
    },
    Row {
        name: "nestkeep_roots_only",
        owner: "153E",
        dets: &[d("tr_policy", "the_nest_rule_keeps_inner_traces_whose_side_traces_inline_calls")],
    },
    Row {
        name: "leafdepth_any",
        owner: "158L",
        dets: &[d("tr_policy", "leafdepth_lifts_the_depth_limit_for_a_leaf_only")],
    },
    Row {
        name: "side_frame_link_never",
        owner: "C38",
        dets: &[d("tr_core", "c38_side_programs")],
    },
    Row {
        name: "frame_short_aborts",
        owner: "K3",
        dets: &[d("tr_core", "k3_frame_loop_programs")],
    },
    Row {
        name: "fretry_never",
        owner: "K3",
        dets: &[d("tr_core", "k3_frame_loop_programs")],
    },
    Row {
        name: "fretry_always",
        owner: "K3",
        dets: &[d("tr_core", "k3_frame_loop_programs")],
    },
    Row {
        name: "sbump_never",
        owner: "BUNDLE-C",
        dets: &[d("tr_core", "bc_sbump_programs")],
    },
    Row {
        name: "fnpromo_never",
        owner: "BUNDLE-C",
        dets: &[dl("tr_policy", "bc_policy")],
    },
    Row {
        name: "fnpromo_repeats",
        owner: "BUNDLE-C",
        dets: &[dl("tr_policy", "bc_policy")],
    },
    Row {
        name: "fnself_never",
        owner: "K6",
        dets: &[dl("tr_policy", "k6_policy")],
    },
    Row {
        name: "fnself_unbounded",
        owner: "K6",
        dets: &[dl("tr_policy", "k6_policy")],
    },
    Row {
        name: "fnself_flag_ignored",
        owner: "K6",
        dets: &[dl("tr_policy", "k6_policy")],
    },
    Row {
        name: "fnself_recursive_ignored",
        owner: "K6",
        dets: &[dl("tr_policy", "k6_policy")],
    },
    Row {
        name: "fnself_mark_skip",
        owner: "K6",
        dets: &[dl("tr_core", "k6_selfrec_programs")],
    },
    Row {
        name: "gm_kind_skip",
        owner: "BUNDLE-GM",
        dets: &[dl("tr_core", "gm_programs")],
    },
    Row {
        name: "gm_no_commit",
        owner: "BUNDLE-GM",
        dets: &[dl("tr_core", "gm_programs")],
    },
    Row {
        name: "gm_end_guard_skip",
        owner: "BUNDLE-GM",
        dets: &[dl("tr_core", "gm_programs")],
    },
    Row {
        name: "gm_storm_guard",
        owner: "BUNDLE-GM",
        dets: &[dl("tr_core", "gm_programs")],
    },
    Row {
        name: "patsite_src_zero",
        owner: "153D",
        dets: &[dl("tr_core", "gm_plus_programs")],
    },
    Row {
        name: "patsite_refused_commit",
        owner: "153D",
        dets: &[dl("tr_core", "gm_plus_programs")],
    },
    Row {
        name: "strfntls_len_off",
        owner: "153D",
        dets: &[dl("tr_core", "strfn_tls_programs")],
    },
    Row {
        name: "rand_storm_guard",
        owner: "C43",
        dets: &[dl("tr_core", "random_storm_programs")],
    },
    Row {
        name: "charn_range_skip",
        owner: "BUNDLE-H",
        dets: &[d("tr_class_a_pb", "lib_char_n_makes_the_bytes_in_order"), d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "charn_order",
        owner: "BUNDLE-H",
        dets: &[d("tr_class_a_pb", "lib_char_n_makes_the_bytes_in_order"), d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "randf_plus_zero",
        owner: "BUNDLE-H",
        dets: &[d("tr_class_a_pb", "lib_randf_follows_math_random")],
    },
    Row {
        name: "randf_scale_off",
        owner: "BUNDLE-H",
        dets: &[d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "lower_is_upper",
        owner: "BUNDLE-H",
        dets: &[d("tr_class_a_pb", "lib_case_and_reverse_follow_the_library"), d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "rep_cap_skip",
        owner: "BUNDLE-H",
        dets: &[d("tr_class_a_pb", "lib_rep_follows_the_library")],
    },
    Row {
        name: "rep_sep_trailing",
        owner: "BUNDLE-H",
        dets: &[d("tr_class_a_pb", "lib_rep_follows_the_library"), d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "libk_lean_cmp_swapped",
        owner: "BUNDLE-H",
        dets: &[d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "libk_lean_char_args",
        owner: "BUNDLE-H",
        dets: &[d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "libk_type_fn_skip",
        owner: "BUNDLE-H",
        dets: &[d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "libk_type_index_off",
        owner: "BUNDLE-H",
        dets: &[d("tr_core", "bh_lib_matrix")],
    },
    Row {
        name: "libcall_default_ignored",
        owner: "BUNDLE-H",
        dets: &[d("tr_policy", "bh_libcall_process_default")],
    },
    Row {
        name: "repcls_guard_skip",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "br_rep_class_guard_gets_a_side_trace")],
    },
    Row {
        name: "tunpack_meta_skip",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "br_lib_matrix")],
    },
    Row {
        name: "tunpack_len_guard_skip",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "br_lib_matrix")],
    },
    Row {
        name: "tunpack_args_guard_skip",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "lc_unpack_matrix")],
    },
    Row {
        name: "tunpack_off_by_one",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "br_lib_matrix")],
    },
    Row {
        name: "tonum_fail_guard_skip",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "br_lib_matrix")],
    },
    Row {
        name: "libk_lean_find_swapped",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "ba_find_matrix")],
    },
    Row {
        name: "tmove_args_guard_skip",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "br_lib_matrix")],
    },
    Row {
        name: "tmove_same_guard_skip",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "br_lib_matrix")],
    },
    Row {
        name: "tmove_order_flip",
        owner: "BUNDLE-R",
        dets: &[d("tr_core", "br_lib_matrix")],
    },
    Row {
        name: "tmove_no_preread",
        owner: "BUNDLE-VA",
        dets: &[d("tr_core", "va_tmove_overlap_programs")],
    },
    Row {
        name: "tmove_interleaved_guards",
        owner: "BUNDLE-TM",
        dets: &[d("tr_core", "tm_tmove_guards_programs")],
    },
    Row {
        name: "seg_root_code_stale",
        owner: "BUNDLE-N",
        dets: &[d("tr_exit", "n2a_segment_snapshots_use_the_segments_prototype_and_code")],
    },
    Row {
        name: "seg_land_proto_stale",
        owner: "BUNDLE-N",
        dets: &[d("tr_exit", "n2a_segment_snapshots_use_the_segments_prototype_and_code")],
    },
    Row {
        name: "retf_callstatus_unchecked",
        owner: "BUNDLE-N",
        dets: &[d("tr_asm", "hand_retf_guards_exit_before_the_pop")],
    },
    Row {
        name: "retf_cframe_unchecked",
        owner: "BUNDLE-N",
        dets: &[d("tr_asm", "hand_retf_guards_exit_before_the_pop")],
    },
    Row {
        name: "retf_site_unchecked",
        owner: "BUNDLE-N",
        dets: &[d("tr_asm", "hand_retf_guards_exit_before_the_pop")],
    },
    Row {
        name: "retf_k_unchecked",
        owner: "BUNDLE-N",
        dets: &[d("tr_asm", "hand_retf_k_checks_tbc_and_open_upvalues")],
    },
    Row {
        name: "retf_shift_off",
        owner: "BUNDLE-N",
        dets: &[d("tr_asm", "hand_retf_pops_natively_and_exits_in_the_caller")],
    },
    Row {
        name: "retf_no_ci_store",
        owner: "BUNDLE-N",
        dets: &[d("tr_asm", "hand_retf_pops_natively_and_exits_in_the_caller")],
    },
    Row {
        name: "retf_no_reloadk",
        owner: "BUNDLE-N",
        dets: &[d("tr_asm", "hand_retf_pops_natively_and_exits_in_the_caller")],
    },
    Row {
        name: "retf_uvrel_cse",
        owner: "BUNDLE-N",
        dets: &[d("tr_ir", "retf_cuts_the_uvrel_cse_chain")],
    },
    Row {
        name: "retf_model_uvrel_unshifted",
        owner: "BUNDLE-N",
        dets: &[d("tr_ir", "retf_in_the_model_rebases_slots_and_uvrel")],
    },
    Row {
        name: "retf_slot_remap_off",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_retf_traces_are_installed")],
    },
    Row {
        name: "retf_results_dest_off",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_retf_traces_are_installed")],
    },
    Row {
        name: "retf_multret_top_unmapped",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_retf_traces_are_installed")],
    },
    Row {
        name: "retf_root_func_stale",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_retf_traces_are_installed")],
    },
    Row {
        name: "retf_ci_stays",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_retf_traces_are_installed")],
    },
    Row {
        name: "retf_known_unshifted",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_n3_programs")],
    },
    Row {
        name: "retf_func_ref_stale",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_n3_programs")],
    },
    Row {
        name: "retf_extent_unshifted",
        owner: "BUNDLE-N",
        dets: &[d("tr_policy", "n3a_child_room_is_translated_by_the_segment")],
    },
    Row {
        name: "retf_maxci_unshifted",
        owner: "BUNDLE-N",
        dets: &[d("tr_policy", "n3a_child_room_is_translated_by_the_segment")],
    },
    Row {
        name: "retf_model_func_stale",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_n3_programs")],
    },
    Row {
        name: "retf_entry_hoist",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_n3_programs")],
    },
    Row {
        name: "retf_entry_checks_past",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_n3_programs")],
    },
    Row {
        name: "retf_untraced_aborts",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_retf_traces_are_installed"), d("tr_core", "nr_n3_programs")],
    },
    Row {
        name: "retf_second_return_aborts",
        owner: "BUNDLE-N",
        dets: &[d("tr_core", "nr_retf_traces_are_installed"), d("tr_core", "nr_n3_programs")],
    },
    Row {
        name: "relink_jumps_to_land",
        owner: "BUNDLE-N",
        dets: &[d("tr_exit", "n3b_link_stub_inputs_equal_the_handlers")],
    },
    Row {
        name: "relink_savedpc_off",
        owner: "BUNDLE-N",
        dets: &[d("tr_exit", "n3b_link_stub_inputs_equal_the_handlers")],
    },
    Row {
        name: "tnext_hdr_never",
        owner: "BUNDLE-H",
        dets: &[d("tr_core", "bh_tnext_peels")],
    },
    Row {
        name: "tnextinl_default_ignored",
        owner: "BUNDLE-H",
        dets: &[d("tr_policy", "bh_tnextinl_process_default")],
    },
    Row {
        name: "promote_skip",
        owner: "BUNDLE-J",
        dets: &[
            d("tr_hashd", "hashd_pairs_order_matches_the_reference"),
            d("tr_hashd", "hashd_promoted_hash_is_the_puc_hash"),
        ],
    },
    Row {
        name: "strtab_idx_raw",
        owner: "BUNDLE-J",
        dets: &[d("tr_hashd", "hashd_string_table_stays_consistent")],
    },
    Row {
        name: "sfc_stale_entry",
        owner: "157K",
        dets: &[d("tr_internfast", "sfc_entry_leaves_the_cache_with_its_string")],
    },
    Row {
        name: "sfc_len_skip",
        owner: "157K",
        dets: &[d("tr_internfast", "sfc_length_is_part_of_the_entry")],
    },
    Row {
        name: "sfc_hit_no_revive",
        owner: "157K",
        dets: &[dl("tr_class_a_pb", "lib_sub_cache_hit_revives_a_dead_string")],
    },
    Row {
        name: "chain_cmp_hash_only",
        owner: "BUNDLE-J",
        dets: &[
            d("tr_hashd", "hashd_string_table_stays_consistent"),
            d("tr_hashd", "hashd_pairs_order_matches_the_reference"),
        ],
    },
    Row {
        name: "record_mainpos_raw",
        owner: "BUNDLE-J",
        dets: &[d("tr_hashd", "hashd_recorder_mainpos_uses_the_puc_hash")],
    },
    Row {
        name: "promote_seed0",
        owner: "BUNDLE-J",
        dets: &[d("tr_hashd", "hashd_promoted_hash_is_the_puc_hash")],
    },
    Row {
        name: "strtag_zero",
        owner: "BUNDLE-M",
        dets: &[d("tr_hashd", "hashd_string_table_stays_consistent"), d("tr_hashd", "hashd_string_table_beyond_the_tag")],
    },
    Row {
        name: "strtag_shift",
        owner: "BUNDLE-M",
        dets: &[d("tr_hashd", "hashd_string_table_stays_consistent"), d("tr_hashd", "hashd_string_table_beyond_the_tag")],
    },
    Row {
        name: "strtag_wide",
        owner: "BUNDLE-M",
        dets: &[d("tr_hashd", "hashd_string_table_beyond_the_tag")],
    },
    Row {
        name: "f2ifl_never",
        owner: "BUNDLE-P",
        dets: &[d("tr_asm", "hand_f2ifl_floor_guard"), d("tr_core", "bp_f2ifl_programs")],
    },
    Row {
        name: "f2ifl_all",
        owner: "BUNDLE-P",
        dets: &[d("tr_asm", "hand_f2ifl_floor_guard"), d("tr_core", "bp_f2ifl_programs")],
    },
    Row {
        name: "bytetail_hi_byte_skip",
        owner: "BUNDLE-P",
        dets: &[d("tr_hashd", "bp_fast_hash_equals_reference")],
    },
    Row {
        name: "rearmside_never",
        owner: "BUNDLE-P",
        dets: &[d("tr_policy", "bp_rearmside_rule"), d("tr_core", "bp_rearmside_programs")],
    },
    Row {
        name: "rearmside_any",
        owner: "BUNDLE-P",
        dets: &[d("tr_policy", "bp_rearmside_rule")],
    },
    Row {
        name: "rearmclean_ignores_faults",
        owner: "C45",
        dets: &[d("tr_core", "bp_rearmside_programs")],
    },
    Row {
        name: "rearmclean_ignores_la",
        owner: "C45",
        dets: &[d("tr_core", "bp_rearmside_programs")],
    },
    Row {
        name: "rearmclean_default_ignored",
        owner: "C45",
        dets: &[d("tr_policy", "bp_process_defaults"), d("tr_core", "bp_rearmside_programs")],
    },
    Row {
        name: "centry_default_ignored",
        owner: "BUNDLE-J",
        dets: &[d("tr_policy", "bj_centry_process_default")],
    },
    Row {
        name: "centry_fnmin_kept",
        owner: "BUNDLE-J",
        dets: &[dl("tr_core", "centry_small_comparator_is_a_root")],
    },
    Row {
        name: "centry_weight_ignored",
        owner: "BUNDLE-J",
        dets: &[dl("tr_core", "centry_small_comparator_is_a_root")],
    },
    Row {
        name: "centry_no_head",
        owner: "BUNDLE-J",
        dets: &[dl("tr_core", "centry_small_comparator_is_a_root")],
    },
    Row {
        name: "centry_not_promoted",
        owner: "BUNDLE-J",
        dets: &[dl("tr_core", "centry_small_comparator_is_a_root")],
    },
    Row {
        name: "centry_black_keeps_entering",
        owner: "BUNDLE-J",
        dets: &[dl("tr_core", "centry_blacklisted_comparator_leaves_c_entry")],
    },
    Row {
        name: "centry_wait_ignored",
        owner: "BUNDLE-J",
        dets: &[dl("tr_core", "centry_registration_waits_for_hot_calls")],
    },
    Row {
        name: "lazy_fill_skip",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_leave_root_zero",
        owner: "BUNDLE-K",
        dets: &[d("tr_exit", "lazy_leave_completes_the_chain_like_the_interpreter")],
    },
    Row {
        name: "lazy_fill_top_off",
        owner: "BUNDLE-K",
        dets: &[d("tr_exit", "lazy_leave_completes_the_chain_like_the_interpreter")],
    },
    Row {
        name: "lazy_fill_trap_skip",
        owner: "BUNDLE-K",
        dets: &[d("tr_exit", "lazy_leave_completes_the_chain_like_the_interpreter")],
    },
    Row {
        name: "lazy_fill_cs_off",
        owner: "BUNDLE-K",
        dets: &[d("tr_exit", "lazy_leave_completes_the_chain_like_the_interpreter")],
    },
    Row {
        name: "lazy_fill_newframe_skip",
        owner: "BUNDLE-K",
        dets: &[d("tr_exit", "lazy_leave_completes_the_chain_like_the_interpreter")],
    },
    Row {
        name: "lazy_fill_th_top_skip",
        owner: "BUNDLE-K",
        dets: &[d("tr_exit", "lazy_leave_completes_the_chain_like_the_interpreter")],
    },
    Row {
        name: "lazy_leave_in_handler_skip",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_rec_cell_plain",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_rec_cell_nozero",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_recfail_no_leave",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_stub_no_leave",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_root_not_set",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_ret_root_unchecked",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs"), dl("tr_core", "bk_lazy_r2_programs")],
    },
    Row {
        name: "lazy_ret_root_stale",
        owner: "BUNDLE-K",
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_mat_no_leave",
        owner: "BUNDLE-K",
        // (`bk_obs5` under the heap verifier's CallInfo-chain check; no program output depends on the fields it skips)
        dets: &[dl("tr_core", "bk_lazy_programs")],
    },
    Row {
        name: "lazy_root_link_root_unset",
        owner: "BUNDLE-K",
        // (a lazy-aware root that ends with a link, `nest=2`, did not store the region root: stale root -> null walk in `lazy_leave`, a crash)
        dets: &[dl("tr_core", "bk_lazy_link_root_programs")],
    },
    Row {
        name: "aidx_disp_ignored",
        owner: "BUNDLE-L",
        dets: &[dl("tr_core", "bl_programs")],
    },
    Row {
        name: "aidx_off8",
        owner: "BUNDLE-L",
        dets: &[dl("tr_core", "bl_programs")],
    },
    Row {
        name: "aidx_body_reuse",
        owner: "BUNDLE-L",
        dets: &[dl("tr_core", "bl_programs")],
    },
    Row {
        name: "bhoist_no_count_guard",
        owner: "BUNDLE-L",
        dets: &[d("tr_loop", "bhoist_replaces_the_body_bounds_checks_by_pre_roll_guards"), dl("tr_core", "bl_programs")],
    },
    Row {
        name: "bhoist_no_first_guard",
        owner: "BUNDLE-L",
        dets: &[d("tr_loop", "bhoist_replaces_the_body_bounds_checks_by_pre_roll_guards"), dl("tr_core", "bl_programs")],
    },
    Row {
        name: "bhoist_no_last_guard",
        owner: "BUNDLE-L",
        dets: &[d("tr_loop", "bhoist_replaces_the_body_bounds_checks_by_pre_roll_guards"), dl("tr_core", "bl_programs")],
    },
    Row {
        name: "bhoist_last_c_off",
        owner: "BUNDLE-L",
        dets: &[d("tr_loop", "bhoist_replaces_the_body_bounds_checks_by_pre_roll_guards"), dl("tr_core", "bl_programs")],
    },
    Row {
        name: "bhoist_bound_variant",
        owner: "BUNDLE-L",
        dets: &[d("tr_loop", "bhoist_keeps_the_checks_it_cannot_cover"), dl("tr_core", "bl_programs")],
    },
    Row {
        name: "bhoist_step_any",
        owner: "BUNDLE-L",
        dets: &[d("tr_loop", "bhoist_keeps_the_checks_it_cannot_cover"), dl("tr_core", "bl_programs")],
    },
    Row {
        name: "ctl_alias_no_guard",
        owner: "5.4 gaps",
        dets: &[d("tr_core", "ctl_alias_programs")],
    },
    Row {
        name: "t1q_eq_same_false",
        owner: "BUNDLE-Q",
        dets: &[d("tr_core", "bq_t1q_programs")],
    },
    Row {
        name: "t1q_eq_nomm_true",
        owner: "BUNDLE-Q",
        dets: &[d("tr_core", "bq_t1q_programs")],
    },
    Row {
        name: "t1q_eq_second_mm_skip",
        owner: "BUNDLE-Q",
        dets: &[d("tr_core", "bq_t1q_programs")],
    },
    Row {
        name: "t1q_mod_sign_skip",
        owner: "BUNDLE-Q",
        dets: &[d("tr_core", "bq_t1q_programs")],
    },
    Row {
        name: "t1q_mod_negzero",
        owner: "BUNDLE-Q",
        dets: &[d("tr_core", "bq_t1q_programs")],
    },
    Row {
        name: "t1q_mod_inf_fix",
        owner: "BUNDLE-Q",
        dets: &[d("tr_core", "bq_t1q_programs")],
    },
    Row {
        name: "amt_get_nil_skip",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_amt_programs")],
    },
    Row {
        name: "amt_set_nil_skip",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_amt_programs")],
    },
    Row {
        name: "amt_set_old_skip",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_amt_programs")],
    },
    Row {
        name: "s1_self_skip",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_ixmm_programs")],
    },
    Row {
        name: "s1_get_dst_off",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_ixmm_programs")],
    },
    Row {
        name: "s1_savedpc_skip",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_ixmm_programs")],
    },
    Row {
        name: "s1_count_skip",
        owner: "BUNDLE-S",
        dets: &[o("tr_core", "bs_ixmm_programs")],
    },
    Row {
        name: "s1_pay_skip",
        owner: "BUNDLE-S",
        dets: &[o("tr_core", "bs_ixmm_programs")],
    },
    Row {
        name: "s1_land_skip",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_ixmm_programs")],
    },
    Row {
        name: "s1_obj_orig",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_ixmm_programs")],
    },
    Row {
        name: "s1_close_skip",
        owner: "BUNDLE-S",
        dets: &[d("tr_core", "bs_ixmm_programs")],
    },
    Row {
        name: "cofuse_room_skip",
        owner: "BUNDLE-T",
        dets: &[d("tr_coro", "co_switch_shapes_match_the_reference")],
    },
    Row {
        name: "cofuse_hook_ignored",
        owner: "BUNDLE-T",
        dets: &[d("tr_coro", "co_hooks_close_and_tracebacks_match_the_reference")],
    },
    Row {
        name: "cofuse_ncalls_skip",
        owner: "BUNDLE-T",
        dets: &[d("tr_coro", "co_cstack_gc_and_overflow_match_the_reference")],
    },
    Row {
        name: "cofuse_finish_op_skip",
        owner: "BUNDLE-T",
        dets: &[d("tr_coro", "co_switch_shapes_match_the_reference")],
    },
    Row {
        name: "cofuse_wanted_nil_skip",
        owner: "BUNDLE-T",
        dets: &[d("tr_coro", "co_switch_shapes_match_the_reference")],
    },
    Row {
        name: "cofuse_results_room_skip",
        owner: "BUNDLE-T",
        dets: &[d("tr_coro", "co_switch_shapes_match_the_reference")],
    },
    Row {
        name: "cofuse_prev_c_ignored",
        owner: "BUNDLE-T",
        dets: &[d("tr_coro", "co_patterns_match_the_reference")],
    },
    Row {
        name: "coyield_yieldable_skip",
        owner: "N2",
        dets: &[d("tr_coro", "co_direct_yield_matches_the_reference")],
    },
    Row {
        name: "coyield_nargs_wrong",
        owner: "N2",
        dets: &[d("tr_coro", "co_direct_yield_matches_the_reference")],
    },
    Row {
        name: "coyield_status_skip",
        owner: "N2",
        dets: &[d("tr_coro", "co_direct_yield_matches_the_reference")],
    },
    Row {
        name: "coinl_err_as_ok",
        owner: "N2",
        dets: &[d("tr_coro", "co_direct_yield_matches_the_reference")],
    },
    Row {
        name: "codirect_hook_ignored",
        owner: "N2b",
        dets: &[d("tr_coro", "co_direct_resume_matches_the_reference")],
    },
    Row {
        name: "codirect_true_skip",
        owner: "N2b",
        dets: &[d("tr_coro", "co_direct_resume_matches_the_reference")],
    },
    Row {
        name: "codirect_nil_pad_skip",
        owner: "N2b",
        dets: &[d("tr_coro", "co_direct_resume_matches_the_reference")],
    },
    Row {
        name: "codirect_rest_flag",
        owner: "N2b",
        dets: &[d("tr_coro", "co_direct_resume_matches_the_reference")],
    },
    Row {
        name: "costart_func_off",
        owner: "N2b",
        dets: &[d("tr_coro", "co_direct_resume_matches_the_reference")],
    },
    Row {
        name: "bv_tail_nil",
        owner: "BUNDLE-V",
        dets: &[d("tr_core", "bv_mm_programs")],
    },
    Row {
        name: "bv_ret_first_nil",
        owner: "BUNDLE-V",
        dets: &[d("tr_core", "bv_mm_programs")],
    },
    Row {
        name: "upbar_skip",
        owner: "BUNDLE-V",
        dets: &[d("tr_record", "bv_upvalue_store_records_the_barrier"), d("tr_core", "bv_upbar_programs"), d("tr_core", "y5_upbar_black_programs")],
    },
    Row {
        name: "upbar_asm_skip",
        owner: "BUNDLE-V",
        dets: &[d("tr_asm", "hand_upvalue_tbar_calls_the_barrier_exactly_for_black_upvalues_and_white_values"), d("tr_core", "y5_upbar_black_programs")],
    },
    Row {
        name: "phi_inplace_nocopy",
        owner: "BUNDLE-Q",
        dets: &[d("tr_core", "q_phi_inplace_programs")],
    },
    Row {
        name: "prune_live_temp",
        owner: "F4",
        dets: &[d("tr_core", "f4_prune_programs")],
    },
    Row {
        name: "prune_local",
        owner: "F4",
        dets: &[d("tr_core", "f4_prune_programs")],
    },
    Row {
        name: "prune_collectable",
        owner: "F4",
        dets: &[d("tr_ir", "prune_snaps_drops_only_dead_numbers")],
    },
    Row {
        name: "prune_loop_carried",
        owner: "F4",
        dets: &[d("tr_core", "f4_prune_programs")],
    },
    Row {
        name: "prune_after_call",
        owner: "F4",
        dets: &[d("tr_core", "f4_prune_programs")],
    },
    Row {
        name: "hstore_nomt_check_skipped",
        owner: "F5",
        dets: &[d("tr_core", "f5_hstore_guard_programs")],
    },
    Row {
        name: "hstore_mt_stale",
        owner: "F5",
        dets: &[d("tr_core", "f5_hstore_guard_programs")],
    },
    Row {
        name: "hstore_known_nonnil_wrong",
        owner: "F5",
        dets: &[d(
            "tr_loop",
            "hstore_after_a_nil_store_keeps_its_old_value_check",
        )],
    },
    Row {
        name: "entry2_transitive_stale",
        owner: "G1",
        dets: &[
            d("tr_asm", "hand_entry_ents_follow_the_chain_and_skip_stored_slots"),
            dl("tr_core", "g1_guard_diet_programs"),
        ],
    },
    Row {
        name: "entry_inherit_wrong_slot",
        owner: "G1",
        dets: &[
            d("tr_asm", "hand_entry_ents_follow_the_chain_and_skip_stored_slots"),
            dl("tr_core", "g1_guard_diet_programs"),
        ],
    },
    Row {
        name: "room_skip_bigger_frame",
        owner: "G1",
        dets: &[
            d("tr_asm", "hand_side_link2_skips_room_checks_only_with_proof"),
            dl("tr_core", "g1_guard_diet_programs"),
        ],
    },
    Row {
        name: "hrefk_fold_wrong_disp",
        owner: "H1",
        dets: &[dl("tr_core", "h1_hkaddr_programs")],
    },
    Row {
        name: "shape_stamp_not_bumped_on_newkey",
        owner: "S4",
        dets: &[d("tr_shape", "shape_clear_on_insert_and_collision")],
    },
    Row {
        name: "shape_collide_move_no_clear",
        owner: "S4",
        dets: &[d("tr_shape", "shape_clear_on_insert_and_collision")],
    },
    Row {
        name: "shape_gc_deadkey_reuse",
        owner: "S4",
        dets: &[d("tr_shape", "shape_clear_on_gc_dead_key_and_weak_clears")],
    },
    Row {
        name: "shape_weak_clear_skip",
        owner: "S4",
        dets: &[d("tr_shape", "shape_clear_on_gc_dead_key_and_weak_clears")],
    },
    Row {
        name: "shape_nr_id_skip",
        owner: "S4",
        dets: &[d("tr_shape", "shape_trace_newref_clears_the_id")],
    },
    Row {
        name: "shape_guard_skipped",
        owner: "S4",
        dets: &[
            d("tr_record", "s4_covered_hrefks_are_dominated_by_their_shape_guard"),
            dl("tr_core", "s4_shape_guard_programs"),
        ],
    },
    Row {
        name: "shape_stale_across_rehash",
        owner: "S4",
        dets: &[d("tr_record", "s4_covered_hrefks_are_dominated_by_their_shape_guard")],
    },
    Row {
        name: "shape_header_fact_kept_over_alloc",
        owner: "S4",
        dets: &[d("tr_record", "s4_covered_hrefks_are_dominated_by_their_shape_guard")],
    },
    Row {
        name: "shape_demote_never",
        owner: "S4",
        dets: &[dl("tr_core", "s4_shape_guard_effectiveness_and_demotion")],
    },
    Row {
        name: "shape_id_reuse",
        owner: "S4",
        dets: &[
            d("tr_shape", "shape_ids_are_content_addressed"),
            dl("tr_core", "s4_shape_guard_programs"),
        ],
    },
    Row {
        name: "shape_miss_counts_hot",
        owner: "S4",
        dets: &[dl("tr_core", "s4_shape_guard_effectiveness_and_demotion")],
    },
    Row {
        name: "shape_fallback_key_skip",
        owner: "S4",
        dets: &[dl("tr_core", "s4_shape_guard_programs")],
    },
    Row {
        name: "shape_nofill_ignored",
        owner: "S4",
        dets: &[dl("tr_core", "s4_shape_guard_effectiveness_and_demotion")],
    },
    Row {
        name: "shape_drop_keeps_cover",
        owner: "S4",
        dets: &[dl("tr_core", "s4_shapemin_programs")],
    },
    // R1 (`regcarry`): register-carrying transitions
    Row {
        name: "carry_plain_no_store",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_drop_move",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_in_drop_move",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_store_dropped",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_exit_tag_skip",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_no_stale_flag",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_dense_skip",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_sig_ignored",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_wb_prune_live",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_demote_copied",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "carry_entry_snap_bare",
        owner: "R1",
        dets: &[dl("tr_core", "r1_regcarry_programs")],
    },
    Row {
        name: "entry_checks_before_budget",
        owner: "K5",
        dets: &[d("tr_core", "r1_entry_check_budget")],
    },
    Row {
        name: "addframe_push_off",
        owner: "H7",
        dets: &[dl("tr_core", "pm3_programs_run_on_traces")],
    },
    Row {
        name: "stack_cmp_strict",
        owner: "H7",
        dets: &[d("tr_asm", "hand_entry_checks_tr6")],
    },
    Row {
        name: "ci_next_wrong_word",
        owner: "H7",
        dets: &[d("tr_asm", "hand_entry_checks_tr6")],
    },
    Row {
        name: "k1_mix_take_a",
        owner: "K1",
        dets: &[d("tr_core", "k1_programs")],
    },
    Row {
        name: "k1_mix_le",
        owner: "K1",
        dets: &[d("tr_core", "k1_programs")],
    },
    Row {
        name: "k1_trm_len_guard_skip",
        owner: "K1",
        dets: &[d("tr_core", "k1_programs")],
    },
    Row {
        name: "k1_trm_pos_guard_skip",
        owner: "K1",
        dets: &[d("tr_core", "k1_programs")],
    },
    Row {
        name: "k1_trm_shift_off",
        owner: "K1",
        dets: &[d("tr_core", "k1_programs")],
    },
    Row {
        name: "k1_trm_last_keep",
        owner: "K1",
        dets: &[d("tr_core", "k1_programs")],
    },
    Row {
        name: "fnrec_mark_skip",
        owner: "K2",
        dets: &[d("tr_core", "k2_methrec_programs")],
    },
    Row {
        name: "fnrec_proto_ignored",
        owner: "K2",
        dets: &[d("tr_core", "k2_methrec_programs")],
    },
    Row {
        name: "slotlive_nil_between",
        owner: "K5",
        dets: &[d("tr_core", "k5_slotlive_programs")],
    },
    Row {
        name: "slotlive_index_off",
        owner: "K5",
        dets: &[d("tr_core", "k5_slotlive_programs")],
    },
    Row {
        name: "slotlive_hload_stale",
        owner: "K5",
        dets: &[d("tr_core", "k5_slotlive_programs")],
    },
    Row {
        name: "bytext_inline_read",
        owner: "L1",
        dets: &[d("tr_core", "f2_programs")],
    },
    Row {
        name: "smallins_order_swap",
        owner: "L2",
        dets: &[d("tr_smallins", "smallins_pairs_order_matches_the_reference")],
    },
    Row {
        name: "growfast_key_any",
        owner: "215BX",
        dets: &[d("tr_growfast", "growfast_layout_matches_the_reference")],
    },
    Row {
        name: "growfast_dense_skip",
        owner: "215BX",
        dets: &[d("tr_growfast", "growfast_layout_matches_the_reference")],
    },
    Row {
        name: "growfast_size_plus1",
        owner: "215BX",
        dets: &[d("tr_growfast", "growfast_layout_matches_the_reference")],
    },
    Row {
        name: "growfast_hashint_any",
        owner: "215BX",
        dets: &[d("tr_growfast", "growfast_layout_matches_the_reference")],
    },
    Row {
        name: "growfast_nil_skip",
        owner: "215BX",
        dets: &[d("tr_growfast", "growfast_layout_matches_the_reference")],
    },
    Row {
        name: "aref_phi_cse",
        owner: "K7",
        dets: &[d("tr_core", "k7_aref_phi_programs")],
    },
    Row {
        name: "lazystub_reloadk",
        owner: "S1L",
        dets: &[d("tr_core", "s1_lazystub_programs")],
    },
    Row {
        name: "lazystub_resume_v8",
        owner: "S1L",
        dets: &[d("tr_core", "s1_lazystub_programs")],
    },
    Row {
        name: "lazystub_resume_xmm",
        owner: "S1L",
        dets: &[d("tr_core", "s1_lazystub_programs")],
    },
    Row {
        name: "lazystub_dbl_skip",
        owner: "S1L",
        dets: &[d("tr_core", "s1_lazystub_programs")],
    },
    Row {
        name: "lazystub_site_rel_pos",
        owner: "S1L",
        dets: &[d("tr_core", "s1_lazystub_programs")],
    },
    Row {
        name: "p1_image_check_skip",
        owner: "P1",
        dets: &[d("tr_core", "p1_presize_programs")],
    },
    Row {
        name: "p1_window_any",
        owner: "P1",
        dets: &[d("tr_core", "p1_presize_programs")],
    },
    Row {
        name: "p1_memo_any",
        owner: "P1",
        dets: &[d("tr_core", "p1_presize_programs")],
    },
    Row {
        name: "p1_memo_dunder",
        owner: "P1",
        dets: &[d("tr_core", "p1_presize_programs")],
    },
    Row {
        name: "presize_no_free",
        owner: "P1",
        dets: &[d("tr_core", "p1_presize_programs")],
    },
    Row {
        name: "h9_inl_push_skip",
        owner: "E1",
        dets: &[d("tr_core", "e1_unroll_programs"), d("tr_core", "s75_recinl_programs")],
    },
    Row {
        name: "h9_inl_savedpc_off",
        owner: "E1",
        dets: &[d("tr_core", "e1_unroll_programs"), d("tr_core", "s75_recinl_programs")],
    },
    Row {
        name: "h9_inl_bump_off",
        owner: "E1",
        dets: &[d("tr_core", "e1_unroll_programs"), d("tr_core", "s75_recinl_programs")],
    },
    Row {
        name: "h9_maxci_short",
        owner: "E1",
        dets: &[d("tr_core", "e1_unroll_programs")],
    },
    Row {
        name: "h9_fallback_never",
        owner: "E1",
        dets: &[dl("tr_policy", "e1_policy")],
    },
    Row {
        name: "h9_fail_penalised",
        owner: "E1",
        dets: &[dl("tr_policy", "e1_policy")],
    },
    Row {
        name: "h9_demote_ignored",
        owner: "E1",
        dets: &[dl("tr_policy", "e1_policy")],
    },
    Row {
        name: "h9_code_rule_never",
        owner: "E1",
        dets: &[d("tr_core", "e1_unroll_policy_programs")],
    },
    Row {
        name: "h9_doom_never",
        owner: "E1",
        dets: &[d("tr_core", "e1_unroll_policy_programs")],
    },
    Row {
        name: "h9_shape_any",
        owner: "E1",
        dets: &[d("tr_core", "e1_unroll_policy_programs")],
    },
    Row {
        name: "idfold_outer_unchecked",
        owner: "E2",
        dets: &[d("tr_core", "e2_idfold_programs")],
    },
    Row {
        name: "idfold_rootret_inner",
        owner: "E2",
        dets: &[d("tr_core", "e2_idfold_programs")],
    },
    Row {
        name: "idfold_ustore_family",
        owner: "E2",
        dets: &[d("tr_core", "e2_idfold_programs")],
    },
    Row {
        name: "idfold_push_proto",
        owner: "E2",
        dets: &[d("tr_core", "e2_idfold_programs")],
    },
    Row {
        name: "lazyloop_retf_ok",
        owner: "E4",
        dets: &[d("tr_core", "e4_lazyloop_programs")],
    },
    Row {
        name: "lazyloop_decide_any",
        owner: "E4",
        dets: &[dl("tr_policy", "e4_policy")],
    },
    Row {
        name: "lazyloop_root_not_set",
        owner: "E4",
        dets: &[d("tr_core", "e4_lazyloop_programs")],
    },
    Row {
        name: "midfold_outer_unchecked",
        owner: "E5",
        dets: &[d("tr_core", "e5_midfold_programs")],
    },
    Row {
        name: "midfold_rootret_inner",
        owner: "E5",
        dets: &[d("tr_core", "e5_midfold_programs")],
    },
    Row {
        name: "midfold_store_family",
        owner: "E5",
        dets: &[d("tr_core", "e5_midfold_programs")],
    },
    Row {
        name: "midfold_recv_any",
        owner: "E5",
        dets: &[d("tr_core", "e5_midfold_programs")],
    },
    Row {
        name: "midfold_push_proto",
        owner: "E5",
        dets: &[d("tr_core", "e5_midfold_programs")],
    },
    Row {
        name: "midfold_reg0_any",
        owner: "E5",
        dets: &[d("tr_core", "e5_midfold_programs")],
    },
    Row {
        name: "midfold_check_true",
        owner: "E5",
        dets: &[d("tr_core", "e5_midfold_programs")],
    },
    Row {
        name: "midfold_first_keep",
        owner: "E5",
        dets: &[dl("tr_policy", "e5_policy")],
    },
    Row {
        name: "lazy_sidefail_no_leave",
        owner: "E6",
        dets: &[d("tr_core", "lz_side_entry_programs")],
    },
    Row {
        name: "dlink_refund_off",
        owner: "E6",
        dets: &[d("tr_core", "e6_dlink_programs"), d("tr_core", "s50_slink_programs")],
    },
    Row {
        name: "dlink_store_skip",
        owner: "E6",
        dets: &[d("tr_core", "e6_dlink_programs"), d("tr_core", "s50_slink_programs")],
    },
    Row {
        name: "dlink_unlink_skip",
        owner: "E6",
        dets: &[d("tr_core", "e6_dlink_programs")],
    },
    Row {
        name: "dlink_vb_fb_nostore",
        owner: "E6",
        dets: &[d("tr_core", "e6_dlink_programs")],
    },
    Row {
        name: "t4_late_start_snap",
        owner: "T4",
        dets: &[d("tr_core", "t4_late_ret_programs")],
    },
    Row {
        name: "hrefo_lsize_skip",
        owner: "T5",
        dets: &[d("tr_record_calls", "t5_object_keys_record_their_guards"), d("tr_core", "t5_object_keys")],
    },
    Row {
        name: "hrefo_hash_64",
        owner: "T5",
        dets: &[d("tr_core", "t5_object_keys_do_not_exit_per_key")],
    },
    Row {
        name: "hrefo_nil_meta_skip",
        owner: "T5",
        dets: &[d("tr_record_calls", "t5_object_keys_record_their_guards"), d("tr_core", "t5_object_keys")],
    },
    Row {
        name: "hrefo_abs_meta_skip",
        owner: "T5",
        dets: &[d("tr_record_calls", "t5_object_keys_record_their_guards"), d("tr_core", "t5_object_keys")],
    },
    Row {
        name: "hrefo_abs_lsize_skip",
        owner: "T5",
        dets: &[d("tr_record_calls", "t5_object_keys_record_their_guards"), d("tr_core", "t5_object_keys")],
    },
    Row {
        name: "tset_key_tag_int",
        owner: "T5",
        dets: &[d("tr_core", "t5_object_keys")],
    },
    Row {
        name: "t7_fnmin_kept",
        owner: "T7",
        dets: &[d("tr_core", "t7_leaf_roots")],
    },
    Row {
        name: "t7_leaf_any",
        owner: "T7",
        dets: &[d("tr_core", "t7_leaf_roots")],
    },
    Row {
        name: "innerlink_prep_never",
        owner: "T9",
        dets: &[d("tr_core", "t9_innerlink_programs")],
    },
    Row {
        name: "innerret_never",
        owner: "T9",
        dets: &[d("tr_core", "t9_innerlink_programs")],
    },
    Row {
        name: "innerret_no_wake",
        owner: "T9",
        dets: &[d("tr_core", "t9_innerlink_programs")],
    },
    Row {
        name: "innerlink_rec_ignored",
        owner: "186AU",
        dets: &[d("tr_core", "z186_reclink_programs")],
    },
    Row {
        name: "t1_jret_site_next",
        owner: "E9",
        dets: &[d("tr_core", "e9_t1call_programs")],
    },
    Row {
        name: "t1_jret_ignore_mark",
        owner: "E9",
        dets: &[d("tr_core", "e9_t1call_programs")],
    },
    Row {
        name: "t1_jret_no_setk",
        owner: "E9",
        dets: &[d("tr_core", "e9_t1call_programs")],
    },
    Row {
        name: "deepprobe_never",
        owner: "DP",
        dets: &[
            d("tr_policy", "dp_policy"),
            d("tr_core", "dp_deep_probe_programs"),
        ],
    },
    Row {
        name: "deepprobe_any_try",
        owner: "DP",
        dets: &[
            d("tr_policy", "dp_policy"),
            d("tr_core", "dp_deep_probe_programs"),
        ],
    },
    Row {
        name: "deepprobe_uniform_keep",
        owner: "DP",
        dets: &[
            d("tr_policy", "dp_policy"),
            d("tr_core", "dp_deep_probe_programs"),
        ],
    },
    Row {
        name: "deepprobe_abort_keeps",
        owner: "DP",
        dets: &[d("tr_policy", "dp_policy")],
    },
    Row {
        name: "retfsel_never",
        owner: "T1",
        dets: &[
            d("tr_policy", "t1_retfsel_policy"),
            d("tr_core", "t1_retfsel_programs"),
        ],
    },
    Row {
        name: "retfsel_untraced_ok",
        owner: "T1",
        dets: &[d("tr_policy", "t1_retfsel_policy")],
    },
    Row {
        name: "retfsel_recursion_ok",
        owner: "T1",
        dets: &[
            d("tr_policy", "t1_retfsel_policy"),
            d("tr_core", "t1_retfsel_programs"),
        ],
    },
    Row {
        name: "retfsel_outer_loop",
        owner: "T1",
        dets: &[d("tr_policy", "t1_retfsel_policy")],
    },
    Row {
        name: "ctor_nil_value",
        owner: "T6",
        dets: &[d("tr_core", "t6_ctor_programs")],
    },
    Row {
        name: "ctor_flags_skip",
        owner: "T6",
        dets: &[d("tr_core", "t6_ctor_programs")],
    },
    Row {
        name: "ctor_layout_skip",
        owner: "T6",
        dets: &[d("tr_shape", "shape_tier1_ctor_clears_the_id")],
    },
    Row {
        name: "ctor_mainpos_off",
        owner: "T6",
        dets: &[d("tr_core", "t6_ctor_programs")],
    },
    Row {
        name: "ctor_collide",
        owner: "T6",
        dets: &[d("tr_core", "t6_ctor_programs")],
    },
    Row {
        name: "ctor_any_reg",
        owner: "T6",
        dets: &[d("tr_core", "t6_ctor_programs")],
    },
    Row {
        name: "t6_mm_big_skip",
        owner: "T6",
        dets: &[d("tr_core", "t6_minmax_programs")],
    },
    Row {
        name: "t6_mm_conv_skip",
        owner: "T6",
        dets: &[d("tr_core", "t6_minmax_programs")],
    },
    Row {
        name: "findp_init_skip",
        owner: "T8",
        dets: &[d("tr_core", "t8_findp_programs")],
    },
    Row {
        name: "findp_caps_skip",
        owner: "T8",
        dets: &[d("tr_core", "t8_findp_programs")],
    },
    Row {
        name: "findp_end_off",
        owner: "T8",
        dets: &[d("tr_core", "t8_findp_programs")],
    },
    Row {
        name: "findp_outcome_skip",
        owner: "T8",
        dets: &[d("tr_core", "t8_findp_programs")],
    },
    Row {
        name: "findm_span_off",
        owner: "T8",
        dets: &[d("tr_core", "t8_findm_programs")],
    },
    Row {
        name: "findm_caps_skip",
        owner: "T8",
        dets: &[d("tr_core", "t8_findm_programs")],
    },
    Row {
        name: "findm_outcome_skip",
        owner: "T8",
        dets: &[d("tr_core", "t8_findm_programs")],
    },
    Row {
        name: "blfirst_never",
        owner: "blfirst",
        dets: &[d("tr_policy", "blfirst_policy")],
    },
    Row {
        name: "blfirst_side_always",
        owner: "blfirst",
        dets: &[d("tr_policy", "blfirst_policy")],
    },
    Row {
        name: "restarts_never",
        owner: "TR24c",
        dets: &[
            d("tr_record", "unstable_rerecords_from_the_new_types"),
            d("tr_core", "tr24c_restarts_programs"),
        ],
    },
    Row {
        name: "restarts_unbounded",
        owner: "TR24c",
        dets: &[d("tr_record", "unstable_rerecords_from_the_new_types")],
    },
    Row {
        name: "heatside_never",
        owner: "T3",
        dets: &[
            d("tr_policy", "t3_heatside_policy"),
            d("tr_core", "t3_heatside_programs"),
        ],
    },
    Row {
        name: "heatside_cap_ignored",
        owner: "T3",
        dets: &[
            d("tr_policy", "t3_heatside_policy"),
            d("tr_core", "t3_heatside_programs"),
        ],
    },
    Row {
        name: "heatside_budget_ignored",
        owner: "T3",
        dets: &[
            d("tr_policy", "t3_heatside_policy"),
            d("tr_core", "t3_heatside_programs"),
        ],
    },
    Row {
        name: "heatwait_ignored",
        owner: "T3",
        dets: &[
            d("tr_policy", "t3_heatside_policy"),
            d("tr_core", "t3_heatside_programs"),
        ],
    },
    Row {
        name: "heatdepth_ignored",
        owner: "T3",
        dets: &[
            d("tr_policy", "t3_heatside_policy"),
            d("tr_core", "t3_heatside_programs"),
        ],
    },
    Row {
        name: "heatdefer_counts_la",
        owner: "T3",
        dets: &[d("tr_policy", "t3_heatside_policy")],
    },
    Row {
        name: "ixfuse_tag_disp0",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "ixfuse_tag_disp_neg",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "ixfuse_pay_disp_pos",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "cloop_cnt_imm2",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "cloop_no_fixup_cnt",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "bh_chunk_end_bias_long",
        owner: "S59",
        dets: &[d("tr_core", "s59_programs")],
    },
    Row {
        name: "bh_refund_skip",
        owner: "S59",
        dets: &[d("tr_core", "s59_count_identity")],
    },
    Row {
        name: "bh_bias_skip",
        owner: "S59",
        dets: &[d("tr_core", "s59_programs")],
    },
    Row {
        name: "bhmin_ignored",
        owner: "S63",
        dets: &[d("tr_core", "s63_bhmin_policy")],
    },
    Row {
        name: "nidx_disp_off1",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "nidx_step_sign",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "nidx_entry_off1",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "leaadd_disp_off1",
        owner: "N1",
        dets: &[d("tr_core", "n1_programs")],
    },
    Row {
        name: "ivr_stub_no_neg",
        owner: "G154",
        dets: &[d("tr_core", "g154_ivreduce_programs")],
    },
    Row {
        name: "ivr_rust_no_neg",
        owner: "G154",
        dets: &[d("tr_core", "g154_ivreduce_programs")],
    },
    Row {
        name: "ivr_flag_dropped",
        owner: "G154",
        dets: &[d("tr_core", "g154_ivreduce_programs")],
    },
    Row {
        name: "ivr_cold_c0",
        owner: "G154",
        dets: &[d("tr_core", "g154_ivreduce_programs")],
    },
    Row {
        name: "ivr_cold_no_neg",
        owner: "G154",
        dets: &[d("tr_core", "g154_nan_cold_path_stays_in_trace")],
    },
    Row {
        name: "ivr_keep_always",
        owner: "G154",
        dets: &[d("tr_core", "g154_array_rec_keeps_phis")],
    },
    Row {
        name: "ivr2_single_ok",
        owner: "G154",
        dets: &[d("tr_core", "g154_ivreduce2_programs")],
    },
    Row {
        name: "aidx2_pre_cse",
        owner: "G154",
        dets: &[d("tr_core", "g154_ivreduce2_programs")],
    },
    Row {
        name: "cspeed_ra_unfuse_skip",
        owner: "C1",
        dets: &[d("tr_core", "c1_cspeed_identical_code")],
    },
    Row {
        name: "cspeed_sink_cand_miss",
        owner: "C1",
        dets: &[d("tr_core", "c1_cspeed_identical_code")],
    },
    Row {
        name: "slink_store_skip",
        owner: "S50",
        dets: &[d("tr_core", "s50_slink_programs")],
    },
    Row {
        name: "slink_tag_skip",
        owner: "S50",
        dets: &[d("tr_core", "s50_slink_programs")],
    },
    Row {
        name: "slink_refund_off",
        owner: "S50",
        dets: &[d("tr_core", "s50_slink_programs")],
    },
    Row {
        name: "slink_count_skip",
        owner: "S50",
        dets: &[d("tr_core", "mixed_string_loops_are_not_flushed_as_ineffective")],
    },
    Row {
        name: "callspill_no_reload",
        owner: "S51",
        dets: &[
            d("tr_ra", "allocation_matches_interpreter"),
            d("tr_core", "s51_rapol_programs"),
        ],
    },
    Row {
        name: "sinkmm_unatt_inline",
        owner: "S52",
        dets: &[d("tr_core", "s52_sinkmm_programs")],
    },
    Row {
        name: "resink_copy_skip",
        owner: "S52",
        dets: &[d("tr_core", "s52_resink_programs")],
    },
    Row {
        name: "resink_flag_ignored",
        owner: "S52",
        dets: &[d("tr_core", "s52_resink_programs")],
    },
    Row {
        name: "resink_rcell_skip",
        owner: "S52",
        dets: &[d("tr_core", "s52_resink_programs")],
    },
    Row {
        name: "resink_revert_slot_off",
        owner: "S52",
        dets: &[d("tr_core", "s52_resink_programs")],
    },
    Row {
        name: "resink_setmt_guard_any",
        owner: "S52",
        dets: &[d("tr_core", "setmt_programs")],
    },
    Row {
        name: "resink_handler_mat",
        owner: "S52",
        dets: &[d("tr_core", "s52_resink_programs")],
    },
    Row {
        name: "fwdsnap_frame_stale",
        // (section 113C: the copy with every snapshot kept runs under `nofwd=0` only)
        owner: "F53",
        dets: &[d("tr_core", "s113_rfwd_programs")],
    },
    Row {
        name: "t1g_close_tbc_skip",
        owner: "R2",
        dets: &[d("tr_core", "r2_genfor_programs")],
    },
    Row {
        name: "t1g_close_level_skip",
        owner: "R2",
        dets: &[d("tr_core", "r2_genfor_programs")],
    },
    Row {
        name: "t1g_next_fn_skip",
        owner: "R2",
        dets: &[d("tr_core", "r2_genfor_programs")],
    },
    Row {
        name: "reroot_never",
        owner: "S59",
        dets: &[d("tr_core", "s60_reroot_programs")],
    },
    Row {
        name: "rerootchk_keep_always",
        owner: "S62",
        dets: &[d("tr_core", "s60_reroot_programs")],
    },
    Row {
        name: "rerootchk_revert_always",
        owner: "S62",
        dets: &[d("tr_core", "s60_reroot_programs")],
    },
    Row {
        name: "regcall_args_rot",
        owner: "S68",
        dets: &[d("tr_core", "s68_regcall_programs")],
    },
    Row {
        name: "regcall_arg2_skip",
        owner: "S68",
        dets: &[d("tr_core", "s68_regcall_programs")],
    },
    Row {
        name: "wgcall_weight_skip",
        owner: "S64",
        dets: &[d("tr_core", "s64_wgcall_programs")],
    },
    Row {
        name: "stitch_cont_refused",
        owner: "S78",
        dets: &[d("tr_core", "s78_stitch_programs")],
    },
    Row {
        name: "stitch_side_never",
        owner: "S78",
        dets: &[d("tr_core", "s78_stitch_programs")],
    },
    Row {
        name: "stitch_tprep_never",
        owner: "S78",
        dets: &[d("tr_core", "s78_stitch_programs")],
    },
    Row {
        name: "gm_end_probe_skip",
        owner: "S78",
        dets: &[d("tr_core", "s78_stitch_programs")],
    },
    Row {
        name: "gmnew_swapped",
        owner: "S78",
        dets: &[d("tr_core", "s78_stitch_programs")],
    },
    Row {
        name: "fmt0_guard_skip",
        owner: "S78",
        dets: &[d("tr_core", "s78_stitch_programs")],
    },
    Row {
        name: "concat_empty_guard_skip",
        owner: "S78",
        dets: &[d("tr_core", "s78_stitch_programs")],
    },
    Row {
        name: "fnleaf_never",
        owner: "S78",
        dets: &[d("tr_core", "s78_fnleaf_programs")],
    },
    Row {
        name: "wgloop_never",
        owner: "S78",
        dets: &[d("tr_core", "s78_wgloop_programs")],
    },
    Row {
        name: "outerlink_never",
        owner: "S78",
        dets: &[d("tr_core", "s78_outerlink_programs")],
    },
    Row {
        name: "stitch_fed_ignored",
        owner: "S78",
        dets: &[d("tr_core", "s78_stitch_programs")],
    },
    Row {
        name: "sideback_no_wait",
        owner: "S76",
        dets: &[d("tr_core", "s76_sideback_programs")],
    },
    Row {
        name: "sideblf_never",
        owner: "S76",
        dets: &[d("tr_core", "s76_sideblf_programs")],
    },
    Row {
        name: "carena_recycle_live",
        owner: "S76",
        dets: &[d("tr_core", "s76_carena_blocks")],
    },
    Row {
        name: "carena_grow_any",
        owner: "S76",
        dets: &[d("tr_core", "s76_carena_blocks")],
    },
    Row {
        name: "fixsum_shift",
        owner: "S76",
        dets: &[d("tr_record", "count_model_is_exact")],
    },
    Row {
        name: "pruneq_copy_all",
        owner: "S76",
        dets: &[d("tr_ir", "prune_snaps_drops_only_dead_numbers")],
    },
    Row {
        name: "t1exit_pc_off",
        owner: "S76",
        dets: &[d("tr_core", "s76_t1exit_programs")],
    },
    Row {
        name: "hdrcse_no_barrier",
        owner: "S76",
        dets: &[d("tr_core", "s76_hdrcse_programs")],
    },
    Row {
        name: "htramp_swap_args",
        owner: "S76",
        dets: &[d("tr_core", "s76_t1exit_programs")],
    },
    Row {
        name: "chain_end_nil",
        owner: "S76",
        dets: &[d("tr_core", "s76_t1exit_programs")],
    },
    Row {
        name: "lzinner_root_store",
        owner: "S83",
        dets: &[d("tr_core", "s83_subtree_programs")],
    },
    Row {
        name: "lzretf_root_pops",
        owner: "S89",
        dets: &[d("tr_core", "s89_lzretf_programs")],
    },
    Row {
        name: "lzretf_alt_refund_off",
        owner: "S89",
        dets: &[
            d("tr_core", "s89_lzretf_programs"),
            d("tr_core", "s98_lzretf_alt_refund_identity"),
        ],
    },
    Row {
        name: "lzretf_alt_snap_refund",
        owner: "S98",
        dets: &[d("tr_core", "s98_lzretf_alt_refund_identity")],
    },
    Row {
        name: "t1_err_refund_skip",
        owner: "S98",
        dets: &[d("tr_core", "s98_lzretf_alt_refund_identity")],
    },
    Row {
        name: "peep_tbar_white_skip",
        owner: "S93",
        dets: &[
            d("tr_core", "s93_peep_programs"),
            d("tr_asm", "e2e_tbar_in_an_incremental_gc_cycle"),
        ],
    },
    Row {
        name: "smallkeys_last_skip",
        owner: "S93",
        dets: &[d("tr_core", "s93_smallkeys_programs")],
    },
    Row {
        name: "gexit_no_resume",
        owner: "S80",
        dets: &[d("tr_core", "s80_gexit_programs")],
    },
    Row {
        name: "gexit_exitno_imm",
        owner: "S80",
        dets: &[d("tr_core", "s80_gexit_programs")],
    },
    Row {
        name: "sinkd_group_any",
        owner: "S85",
        dets: &[d("tr_core", "c1_cspeed_identical_code")],
    },
    Row {
        name: "fwdk_key_shift",
        owner: "S85",
        dets: &[d("tr_core", "c1_cspeed_identical_code")],
    },
    Row {
        name: "asmfuse_no_reload",
        owner: "S87",
        dets: &[d("tr_core", "s87_asmfuse_programs")],
    },
    Row {
        name: "asmfuse_no_store",
        owner: "S87",
        dets: &[d("tr_core", "s87_asmfuse_programs")],
    },
    Row {
        name: "asmfuse_two_addr",
        owner: "S87",
        dets: &[d("tr_core", "s87_asmfuse_programs")],
    },
    Row {
        name: "asmfuse_call_live",
        owner: "S87",
        dets: &[d("tr_core", "s87_asmfuse_programs")],
    },
    Row {
        name: "fusecov_patch_skip",
        owner: "S91",
        dets: &[d("tr_core", "s91_fusecov_programs")],
    },
    Row {
        name: "fusecov_rrg_skip",
        owner: "S91",
        dets: &[d("tr_core", "s91_fusecov_programs")],
    },
    Row {
        name: "fusecov_home_lost",
        owner: "S103",
        dets: &[d("tr_core", "s103_fusehome_programs")],
    },
    Row {
        name: "tfck_ignored",
        owner: "S103",
        dets: &[d("tr_core", "s103_tfck_programs")],
    },
    Row {
        name: "headadapt_rel_off",
        owner: "S107",
        dets: &[d("tr_core", "s107_headadapt_programs")],
    },
    Row {
        name: "headadapt_no_margin",
        owner: "S107",
        dets: &[d("tr_core", "s107_headadapt_decide")],
    },
    Row {
        name: "headadapt_slowest",
        owner: "S107",
        dets: &[d("tr_core", "s107_headadapt_decide")],
    },
    Row {
        name: "headadapt_cost_ignored",
        owner: "S107",
        dets: &[d("tr_core", "s107_headadapt_decide")],
    },
    Row {
        name: "headadapt_no_reenter",
        owner: "S107",
        dets: &[d("tr_core", "s107_headadapt_cut_programs")],
    },
    Row {
        name: "headadapt_warm_ignored",
        owner: "S107",
        dets: &[d("tr_core", "s107_headadapt_cut_programs")],
    },
    Row {
        name: "eflazy_ignored",
        owner: "S81",
        dets: &[d("tr_core", "s81_eflazy_programs")],
    },
    Row {
        name: "mrset_vals_reversed",
        owner: "S84",
        dets: &[d("tr_core", "s84_mrset_programs")],
    },
    Row {
        name: "dlink_oracle_first",
        owner: "S97",
        dets: &[
            d("tr_core", "s93_latent_stale_slot"),
            d("tr_core", "retf54_sift_program"),
        ],
    },
    Row {
        name: "dj_sig_ignored",
        owner: "187AV",
        dets: &[d("tr_runtime", "dj_sites_follow_the_offer_of_the_head_and_leave_with_their_trace"), d("tr_core", "z187_dj_programs")],
    },
    Row {
        name: "dj_room_ignored",
        owner: "187AV",
        dets: &[d("tr_runtime", "dj_sites_follow_the_offer_of_the_head_and_leave_with_their_trace"), d("tr_core", "z187_dj_programs")],
    },
    Row {
        name: "dj_unpatch_skip",
        owner: "187AV",
        dets: &[d("tr_runtime", "dj_sites_follow_the_offer_of_the_head_and_leave_with_their_trace"), d("tr_core", "z187_dj_programs")],
    },
    Row {
        name: "dj_site_stale",
        owner: "187AV",
        dets: &[d("tr_runtime", "dj_sites_follow_the_offer_of_the_head_and_leave_with_their_trace")],
    },
    Row {
        name: "dj_rec_stale",
        owner: "187AV",
        dets: &[d("tr_runtime", "dj_sites_follow_the_offer_of_the_head_and_leave_with_their_trace")],
    },
    Row {
        name: "dj_flush_restore_skip",
        owner: "187AV",
        dets: &[d("tr_runtime", "dj_sites_follow_the_offer_of_the_head_and_leave_with_their_trace")],
    },
    Row {
        name: "nfroot_proof_ignored",
        owner: "201BJ",
        dets: &[d("tr_core", "z201_nfroot_programs"), d("tr_runtime", "nfroot_push_sites_follow_the_proof_and_the_offer_of_the_head")],
    },
    Row {
        name: "nfroot_offer_stale",
        owner: "201BJ",
        dets: &[d("tr_runtime", "nfroot_push_sites_follow_the_proof_and_the_offer_of_the_head")],
    },
    Row {
        name: "nfroot_facts_all_int",
        owner: "201BJ",
        dets: &[d("tr_core", "z201_nfroot_programs")],
    },
    Row {
        name: "nfroot_facts_off_by_one",
        owner: "201BJ",
        dets: &[d("tr_core", "z201_nfroot_programs")],
    },
    Row {
        name: "nfroot_i2_room_skip",
        owner: "201BJ",
        dets: &[d("tr_core", "z201_nfroot_programs")],
    },
    Row {
        name: "nfroot_i2_load_skip",
        owner: "201BJ",
        dets: &[d("tr_core", "z201_nfroot_programs")],
    },
    Row {
        name: "tailf_args_unshifted",
        owner: "S86",
        dets: &[d("tr_core", "s86_tailf_programs")],
    },
    Row {
        name: "tailf_seg_proto_stale",
        owner: "S86",
        dets: &[d("tr_core", "s86_tailf_programs")],
    },
    Row {
        name: "tailf_func_ref_stale",
        owner: "S86",
        dets: &[d("tr_core", "s86_tailf_programs")],
    },
    Row {
        name: "tailf_func_store_skip",
        owner: "S86",
        dets: &[d("tr_core", "s86_tailf_programs")],
    },
    Row {
        name: "tailf_kcache_skip",
        owner: "S86",
        dets: &[d("tr_core", "s86_tailf_programs")],
    },
    Row {
        name: "tailf_cist_tail_skip",
        owner: "S86",
        dets: &[d("tr_core", "s86_tailf_programs")],
    },
    Row {
        name: "tailf0_never",
        owner: "S101",
        dets: &[d("tr_core", "s101_tailf0_programs")],
    },
    Row {
        name: "tailf0_code_by_pops",
        owner: "S101",
        dets: &[d("tr_core", "s101_tailf0_programs")],
    },
    Row {
        name: "tailnat0_never",
        owner: "S101",
        dets: &[d("tr_core", "s101_tailf0_programs")],
    },
    Row {
        name: "gmtid_guard_skip",
        owner: "S102",
        dets: &[d("tr_core", "s102_gmtid_programs")],
    },
    Row {
        name: "gmtid_never",
        owner: "S102",
        dets: &[d("tr_core", "s102_gmtid_programs")],
    },
    Row {
        name: "abpred_never",
        owner: "S104",
        dets: &[d("tr_core", "s104_abpred_programs")],
    },
    Row {
        name: "abpred_fnsig_ignored",
        owner: "S104",
        dets: &[d("tr_core", "s104_abpred_programs")],
    },
    Row {
        name: "tickjit_ignored",
        owner: "S104",
        dets: &[d("tr_core", "s104_tickjit_programs")],
    },
    Row {
        name: "cloopmv_snap_ignored",
        owner: "S102",
        dets: &[d("tr_core", "s102_cloopmv_programs")],
    },
    Row {
        name: "numw_res_kind_skip",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_load_tag_any",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_load_range_skip",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_restore_float",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_snap_kind_skip",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_sink_kind_skip",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_negzero_kept",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_nz_kept",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_site_never",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "numw_big_int_mixed",
        owner: "S108",
        dets: &[d("tr_core", "s108_numwiden_programs")],
    },
    Row {
        name: "strtoinl_long_ok",
        owner: "S110",
        dets: &[d("tr_core", "s110_strto_matrix")],
    },
    Row {
        name: "strtoinl_digit_any",
        owner: "S110",
        dets: &[d("tr_core", "s110_strto_matrix")],
    },
    Row {
        name: "purebx_off_by_one",
        owner: "S110",
        dets: &[d("tr_core", "s110_strto_matrix")],
    },
    Row {
        name: "cloopsp_never",
        owner: "S110",
        dets: &[d("tr_core", "s110_cloopsp_programs")],
    },
    Row {
        name: "loopdebt_ignored",
        owner: "S105",
        dets: &[d("tr_core", "s105_dynloop_programs")],
    },
    Row {
        name: "dynpol_nested_ignored",
        owner: "S105",
        dets: &[d("tr_core", "s105_dynloop_programs")],
    },
    Row {
        name: "t1cowrap_nres_off",
        owner: "S105",
        dets: &[d("tr_core", "s105_cowrap_programs")],
    },
    Row {
        name: "coyield_t1_nvals_off",
        owner: "S118",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "cowsw_true_skip",
        owner: "S118",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "cowsw_nil_pad_skip",
        owner: "S118",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "cowsw_ncalls_skip",
        owner: "S118",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "sinkdead_never",
        owner: "S111",
        dets: &[d("tr_core", "s111_sinkdead_programs")],
    },
    Row {
        name: "sinkdead_any_slot",
        owner: "S111",
        dets: &[d("tr_core", "s111_sinkdead_programs")],
    },
    Row {
        name: "sinkdead_caller_pc",
        owner: "S111",
        dets: &[d("tr_core", "s111_sinkdead_programs")],
    },
    Row {
        name: "hdrbar_never",
        owner: "S111",
        dets: &[d("tr_core", "s111_hdrbar_programs")],
    },
    Row {
        name: "hdrbar_no_cut",
        owner: "S111",
        dets: &[d("tr_core", "s111_hdrbar_programs")],
    },
    Row {
        name: "hdrbar_tab_no_cut",
        owner: "S111",
        dets: &[d("tr_core", "s111_hdrbar_programs")],
    },
    Row {
        name: "hdrbar_fresh_any",
        owner: "S111",
        dets: &[d("tr_core", "s111_hdrbar_programs")],
    },
    Row {
        name: "hdrbar_newref_any_table",
        owner: "S111",
        dets: &[d("tr_core", "s111_hdrbar_programs")],
    },
    Row {
        name: "hdrbar_rolled_any",
        owner: "S111",
        dets: &[d("tr_core", "s111_hdrbar_programs")],
    },
    Row {
        name: "sinkphi_never",
        owner: "S111",
        dets: &[d("tr_core", "s111_sinkphi_programs")],
    },
    Row {
        name: "sinkphi_stale_field",
        owner: "S111",
        dets: &[d("tr_core", "s111_sinkphi_programs")],
    },
    Row {
        name: "coalloc_free_hdr",
        owner: "S111T",
        dets: &[d("tr_coalloc", "coalloc_matches_two_step_and_counts")],
    },
    Row {
        name: "coalloc_moveout_count",
        owner: "S111T",
        dets: &[d("tr_coalloc", "coalloc_matches_two_step_and_counts")],
    },
    Row {
        name: "coalloc_lastfree_off",
        owner: "S111T",
        dets: &[d("tr_coalloc", "coalloc_matches_two_step_and_counts")],
    },
    Row {
        name: "mattpl_val_order",
        owner: "S111T",
        dets: &[d("tr_core", "s111_mattpl_programs")],
    },
    Row {
        name: "mattpl_never",
        owner: "S111T",
        dets: &[d("tr_core", "s111_mattpl_programs")],
    },
    Row {
        name: "tnewlean_sizes_swapped",
        owner: "S111T",
        dets: &[d("tr_core", "s111_tnew_matrix")],
    },
    Row {
        name: "tnewinl_never",
        owner: "S111T",
        dets: &[d("tr_core", "s111_tnew_matrix")],
    },
    Row {
        name: "tnewinl_no_gc_check",
        owner: "S111T",
        dets: &[d("tr_core", "s111_tnew_matrix")],
    },
    Row {
        name: "tnewinl_count_skip",
        owner: "S111T",
        dets: &[d("tr_core", "s111_tnew_matrix")],
    },
    Row {
        name: "tnewinl_node_stale",
        owner: "S111T",
        dets: &[d("tr_core", "s111_tnew_matrix")],
    },
    Row {
        name: "tnewinl_empty_node",
        owner: "S111T",
        dets: &[d("tr_core", "s111_tnew_matrix")],
    },
    Row {
        name: "tnewinl_arr_hint_skip",
        owner: "S182AQ",
        dets: &[d("tr_core", "s182_tnewarr_matrix")],
    },
    Row {
        name: "tnewinl_arr_cap_exact",
        owner: "S182AQ",
        dets: &[d("tr_core", "s182_tnewarr_matrix")],
    },
    Row {
        name: "farr_nan_skip",
        owner: "S111L",
        dets: &[d("tr_core", "s111_farr_programs")],
    },
    Row {
        name: "farr_chk_skip",
        owner: "S111L",
        dets: &[d("tr_core", "s111_farr_programs")],
    },
    Row {
        name: "farr_clear_skip",
        owner: "S111L",
        dets: &[d("tr_core", "s111_farr_programs")],
    },
    Row {
        name: "farr_chk_stale",
        owner: "S111L",
        dets: &[d("tr_core", "s111_farr_programs")],
    },
    Row {
        name: "farr_chk_hoist_any",
        owner: "S111L",
        dets: &[d("tr_core", "s111_farr_programs")],
    },
    Row {
        name: "farr_nil_payload_skip",
        owner: "S111L",
        dets: &[d("tr_core", "s111_farr_programs")],
    },
    Row {
        name: "farr_fill_skip",
        owner: "S111L",
        dets: &[d("tr_core", "s111_farr_programs")],
    },
    Row {
        name: "farr_core_clear_skip",
        owner: "S111L",
        dets: &[d("tr_core", "s111_farr_programs")],
    },
    Row {
        name: "streqx_never",
        owner: "S111L",
        dets: &[d("tr_core", "s111_lib_programs")],
    },
    Row {
        name: "streqx_ptr_eq_ne",
        owner: "S111L",
        dets: &[d("tr_core", "s111_lib_programs")],
    },
    Row {
        name: "streqx_len_diff_eq",
        owner: "S111L",
        dets: &[d("tr_core", "s111_lib_programs")],
    },
    Row {
        name: "streqx_tail_ne_eq",
        owner: "S111L",
        dets: &[d("tr_core", "s111_lib_programs")],
    },
    Row {
        name: "bhcall_never",
        owner: "S111L",
        dets: &[d("tr_core", "s111_lib_programs")],
    },
    Row {
        name: "prunenil_never",
        owner: "S111L",
        dets: &[d("tr_core", "s111_lib_programs")],
    },
    Row {
        name: "caseid_any",
        owner: "S111L",
        dets: &[d("tr_core", "s111_lib_programs")],
    },
    Row {
        name: "recx_retk_never",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_retk_in_for",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_tstitch_never",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_tinl_never",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_nilfill_never",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_etop_never",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_etop_unchecked",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_etop_entry_snap_bare",
        owner: "S117",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_foreign_cs_any",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recx_foreign_k_stale",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "topstub_never",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "topstub_off_by_one",
        owner: "S111B",
        dets: &[d("tr_core", "s111_recx_programs")],
    },
    Row {
        name: "recd_model_light_always",
        owner: "S111R",
        dets: &[d("tr_core", "r111_recorder_levers")],
    },
    Row {
        name: "recd_pool_dirty",
        owner: "S111R",
        dets: &[d("tr_core", "r111_recorder_levers")],
    },
    Row {
        name: "recd_journal_no_undo",
        owner: "S111R",
        dets: &[d("tr_ir", "r111_slotmap_journal_restores_the_start")],
    },
    Row {
        name: "recd_foldq_sub_norule",
        owner: "S111R",
        dets: &[d("tr_ir", "r111_quick_fold_is_the_fold")],
    },
    Row {
        name: "recd_tlpred_never",
        owner: "S111R",
        dets: &[d("tr_core", "r111_tlpred_programs")],
    },
    Row {
        name: "t1c_peephole_keep_jmp",
        owner: "S111R",
        dets: &[d("tr_core", "r111_recorder_levers")],
    },
    Row {
        name: "t1c_types_drop_last",
        owner: "S111R",
        dets: &[d("tr_core", "r111_recorder_levers")],
    },
    Row {
        name: "lzexit_stale_loc",
        owner: "S111",
        dets: &[d("tr_core", "s111_lazyexit_programs")],
    },
    Row {
        name: "lzexit_gprs_none",
        owner: "S111",
        dets: &[d("tr_core", "s111_lazyexit_programs")],
    },
    Row {
        name: "denc_defer_tag_lost",
        owner: "S111",
        dets: &[d("tr_core", "s111_denc_programs")],
    },
    Row {
        name: "bhtbar_never",
        owner: "S111B",
        dets: &[d("tr_core", "s111_bhtbar_programs")],
    },
    Row {
        name: "farr_grant_noscan",
        owner: "S116",
        dets: &[d("tr_core", "s116_farr_programs")],
    },
    Row {
        name: "farrdup_across_call",
        owner: "S116",
        dets: &[d("tr_core", "s116_farr_programs")],
    },
    Row {
        name: "farrdup_load_any",
        owner: "S116",
        dets: &[d("tr_core", "s116_farr_programs")],
    },
    Row {
        name: "loop2_seen_stale",
        owner: "S112",
        dets: &[d("tr_core", "s112_levers_programs")],
    },
    Row {
        name: "loop2_memo_shift",
        owner: "S112",
        dets: &[d("tr_core", "s112_levers_programs")],
    },
    Row {
        name: "be2_home_multi_keep",
        owner: "S112",
        dets: &[d("tr_ra", "several_loads_of_a_slot_lose_their_homes_alike")],
    },
    Row {
        name: "enc2_label_shift",
        owner: "S112",
        dets: &[d("tr_core", "c1_cspeed_identical_code")],
    },
    Row {
        name: "sink2_last_user_miss",
        owner: "S112",
        dets: &[d("tr_core", "s112_levers_programs")],
    },
    Row {
        name: "fwd2_same_key_skip",
        owner: "S112",
        dets: &[d("tr_core", "s112_levers_programs")],
    },
    Row {
        name: "rfwd_kill_skip",
        owner: "S113C",
        dets: &[
            d("tr_core", "s113_rfwd_programs"),
            d("tr_loop", "rfwd_barriers_on_hand_made_recordings"),
        ],
    },
    Row {
        name: "rfwd_no_barrier",
        owner: "S113C",
        dets: &[
            d("tr_core", "s113_rfwd_programs"),
            d("tr_loop", "rfwd_barriers_on_hand_made_recordings"),
        ],
    },
    Row {
        name: "midx_group_store_ignored",
        owner: "S113C",
        dets: &[d("tr_core", "s113_rfwd_programs")],
    },
    Row {
        name: "rfwd_elided_snap_late",
        owner: "S113C",
        dets: &[d("tr_core", "s113_rfwd_programs")],
    },
    Row {
        name: "rfwd_escape_never",
        owner: "S113C",
        dets: &[d("tr_loop", "rfwd_barriers_on_hand_made_recordings")],
    },
    Row {
        name: "rfwd_consts_as_recorded",
        owner: "S113C",
        dets: &[d("tr_core", "identical_regeneration_is_not_installed")],
    },
    Row {
        name: "loop3_snap_unset",
        owner: "S113C",
        dets: &[d("tr_core", "s112_levers_programs")],
    },
    Row {
        name: "recmemo_epoch_ignored",
        owner: "S114C",
        dets: &[d("tr_core", "s114_rec_programs")],
    },
    Row {
        name: "kmemo_unverified",
        owner: "S114C",
        dets: &[d("tr_core", "s114_rec_programs")],
    },
    Row {
        name: "stepinfo_cost_zero",
        owner: "S114C",
        dets: &[d("tr_record", "count_model_is_exact")],
    },
    Row {
        name: "res115_pc_next",
        owner: "S115C",
        dets: &[d("tr_core", "s112_levers_programs")],
    },
    Row {
        name: "be2_enc_drop_store",
        owner: "S113D",
        dets: &[d("tr_core", "s113_be2_programs")],
    },
    Row {
        name: "be2_link_fix_base",
        owner: "S113D",
        dets: &[d("tr_core", "s113_be2_programs")],
    },
    Row {
        name: "be2_enc_disp32",
        owner: "S113D",
        dets: &[d("tr_core", "s113_be2_programs")],
    },
    Row {
        name: "facts_snap_first_late",
        owner: "S114D",
        dets: &[d("tr_core", "s113_be2_programs")],
    },
    Row {
        name: "snaplocs_start_prev",
        owner: "S114D",
        dets: &[d("tr_core", "s111_lazyexit_programs")],
    },
    Row {
        name: "xdefer_check_skip",
        owner: "S114D",
        dets: &[d("tr_core", "s1_lazystub_programs")],
    },
    Row {
        name: "fa_exitmap_no_pin",
        owner: "S115D",
        dets: &[d("tr_core", "s113_be2_programs")],
    },
    Row {
        name: "benc_imm8_wide",
        owner: "S115D",
        dets: &[d("tr_core", "s113_be2_programs")],
    },
    Row {
        name: "fastemit_cmp_cc",
        owner: "S200BI",
        dets: &[d("tr_core", "s200_fastemit_programs")],
    },
    Row {
        name: "fastemit_fload_off",
        owner: "S200BI",
        dets: &[d("tr_core", "s200_fastemit_programs")],
    },
    Row {
        name: "fastemit_sload_tag",
        owner: "S200BI",
        dets: &[d("tr_core", "s200_fastemit_programs")],
    },
    Row {
        name: "fastemit_eqref_cc",
        owner: "S200BI",
        dets: &[d("tr_core", "s200_fastemit_programs")],
    },
    Row {
        name: "fastemit_fcmp_cc",
        owner: "S200BI",
        dets: &[d("tr_core", "s200_fastemit_programs")],
    },
    Row {
        name: "fastemit_hk_val",
        owner: "S200BI",
        dets: &[d("tr_core", "s200_fastemit_programs")],
    },
    Row {
        name: "fastemit_hk_tag",
        owner: "S200BI",
        dets: &[d("tr_core", "s200_fastemit_programs")],
    },
    Row {
        name: "fastemit_tnew_class",
        owner: "S209BR",
        dets: &[d("tr_core", "s209_tnew_fastemit")],
    },
    Row {
        name: "fastemit_tnew_label",
        owner: "S209BR",
        dets: &[d("tr_core", "s209_tnew_fastemit")],
    },
    Row {
        name: "fastemit_tnew_hdr",
        owner: "S209BR",
        dets: &[d("tr_core", "s209_tnew_fastemit")],
    },
    Row {
        name: "fastemit_tnew_save",
        owner: "S209BR",
        dets: &[d("tr_core", "s209_tnew_fastemit")],
    },
    Row {
        name: "fastemit_tnew_old_live",
        owner: "S212BU",
        dets: &[d("tr_core", "s212_tnew_old_fastemit")],
    },
    Row {
        name: "xvouch_all",
        owner: "S115D",
        dets: &[d("tr_core", "s1_lazystub_programs")],
    },
    Row {
        name: "sinklive_memo_any",
        owner: "S120A",
        dets: &[d("tr_core", "s111_sinkdead_programs")],
    },
    Row {
        name: "uvge_never_exits",
        owner: "S120A",
        dets: &[d("tr_asm", "hand_uvge_range_guard_exits_for_upvalues_inside_the_frame")],
    },
    Row {
        name: "pollgc_never",
        owner: "S122B",
        dets: &[d("tr_core", "s122b_gcfix_counters")],
    },
    Row {
        name: "uvkroot_skip",
        owner: "S122B",
        dets: &[d("tr_core", "s122b_gcfix_counters")],
    },
    Row {
        name: "shaperes_never",
        owner: "S122B",
        dets: &[d("tr_core", "s122b_gcfix_counters")],
    },
    Row {
        name: "lazy_side_region_unset",
        owner: "S124B",
        dets: &[d(
            "tr_asm",
            "hand_lazy_side_region_stores_the_region_root",
        )],
    },
    Row {
        name: "hdrbar_worth_any",
        owner: "S124B",
        dets: &[d("tr_core", "s124b_hdrbar_worth")],
    },
    Row {
        name: "fnfam_key_shallow",
        owner: "S127B",
        dets: &[d("tr_core", "s127b_fnfam_counters")],
    },
    Row {
        name: "fnfam_any_fn",
        owner: "S127B",
        dets: &[d("tr_core", "s127b_fnfam_counters")],
    },
    Row {
        name: "fam_cache_one",
        owner: "S127B",
        dets: &[d("tr_core", "s127b_fnfam_counters")],
    },
    Row {
        name: "fnfam_recursive",
        owner: "S127B",
        dets: &[d("tr_core", "s127b_fnfam_counters")],
    },
    Row {
        name: "closrec_any_next",
        owner: "S129B",
        dets: &[d("tr_core", "s129b_closrec_programs")],
    },
    Row {
        name: "closrec_swap_vals",
        owner: "S129B",
        dets: &[d("tr_core", "s129b_closrec_programs")],
    },
    Row {
        name: "sidefnh_no_member",
        owner: "S129B",
        dets: &[d("tr_core", "s129b_fnloop_programs")],
    },
    Row {
        name: "fnineff_any_fn",
        owner: "S129B",
        dets: &[d("tr_core", "fn_root_with_a_mixed_path_is_flushed_ineffective")],
    },
    Row {
        name: "closrec_inherit_copy",
        owner: "S129B",
        dets: &[d("tr_core", "s129b_closrec_programs")],
    },
    Row {
        name: "hdrbar_predict_never",
        owner: "S131B",
        dets: &[d("tr_core", "s131b_hdrbar_predict")],
    },
    Row {
        name: "hdrbar_nopeel_forgotten",
        owner: "S131B",
        dets: &[d("tr_core", "s131b_hdrbar_predict")],
    },
    Row {
        name: "hdrbar_small_never",
        owner: "S221",
        dets: &[d("tr_core", "s221_hdrbar_smallpeel")],
    },
    Row {
        name: "hdrbar_small_gmatch",
        owner: "S221",
        dets: &[d("tr_core", "s221_hdrbar_smallpeel")],
    },
    Row {
        name: "hdrbar_small_presize",
        owner: "S221",
        dets: &[d("tr_core", "p1_presize_programs")],
    },
    Row {
        name: "hdrbar_small_reflush",
        owner: "S221",
        dets: &[d("tr_core", "s221_hdrbar_smallpeel")],
    },
    Row {
        name: "retf_caller_unroll",
        owner: "S131B",
        dets: &[d("tr_core", "s131b_retf_programs")],
    },
    Row {
        name: "retf_popcont_any",
        owner: "S131B",
        dets: &[d("tr_core", "s131b_retf_programs")],
    },
    Row {
        name: "cofasty_any",
        owner: "S120D",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "cofasty_fw_one",
        owner: "S120D",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "coswitch_hook_ignored",
        owner: "S156J",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "coswitch_ccalls_skip",
        owner: "S156J",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "coswitch_rehook_skip",
        owner: "S156J",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "lfp_any_differ",
        owner: "S120D",
        dets: &[d("tr_core", "s120d_lfp_programs")],
    },
    Row {
        name: "lfp_seed_raw",
        owner: "S120D",
        dets: &[d("tr_core", "s120d_lfp_programs")],
    },
    Row {
        name: "lfp_inline_eq",
        owner: "S120D",
        dets: &[d("tr_core", "s120d_lfp_programs")],
    },
    Row {
        name: "bmi2_shift_dir",
        owner: "S120D",
        dets: &[d("tr_core", "s120d_shift_programs")],
    },
    Row {
        name: "t1ic_tag_skip",
        owner: "S121D",
        dets: &[d("tr_core", "s121d_ic_programs")],
    },
    Row {
        name: "t1ic_key_skip",
        owner: "S121D",
        dets: &[d("tr_core", "s121d_ic_programs")],
    },
    Row {
        name: "coyx_as_error",
        owner: "S121D",
        dets: &[d("tr_core", "s118_coent_programs")],
    },
    Row {
        name: "coswitch_ident_skip",
        owner: "S121D",
        dets: &[d("tr_core", "s121d_cosw_programs")],
    },
    Row {
        name: "coswitch_hook_skip",
        owner: "S121D",
        dets: &[d("tr_core", "s121d_cosw_programs")],
    },
    Row {
        name: "concat_fast_len",
        owner: "S121D",
        dets: &[d("tr_core", "s121d_concat_programs")],
    },
    Row {
        name: "concat_fold_no_pin",
        owner: "CFOLD",
        dets: &[d("tr_core", "concat_const_programs")],
    },
    Row {
        name: "t1cold_mixed_type",
        owner: "S123F",
        dets: &[d("tr_core", "s123f_cold_programs")],
    },
    Row {
        name: "sihead_all_skipped",
        owner: "S128V",
        dets: &[dl("tr_core", "nest_links"), dl("tr_core", "frame_links_and_stitches")],
    },    Row {
        name: "hrefk_memo_epoch_ignored",
        owner: "S128V",
        dets: &[d("tr_core", "s114_rec_programs")],
    },
    Row {
        name: "loop4_snap_moved",
        owner: "S135C",
        dets: &[d("tr_core", "s135c_loop4_programs")],
    },
    Row {
        name: "stubn_wait_ignored",
        owner: "S135C",
        dets: &[d("tr_core", "s135c_stubn_programs")],
    },
    Row {
        name: "quiet_heads",
        owner: "S136Q",
        dets: &[dl("tr_core", "nest_links"), dl("tr_core", "frame_links_and_stitches")],
    },
    Row {
        name: "fwdchain_may_ignored",
        owner: "S136Q",
        dets: &[d("tr_core", "s114_rec_programs")],
    },
    Row {
        name: "stubn_count_plain",
        owner: "S136X",
        dets: &[d("tr_core", "s136x_stubn_formation")],
    },
    Row {
        name: "lazyhash_late_zero",
        owner: "S136X",
        dets: &[dl("tr_core", "identical_regeneration_is_not_installed")],
    },
    Row {
        name: "v3_fwd_may_as_must",
        owner: "S138P",
        dets: &[d("tr_v3", "fold_cse_forwarding")],
    },
    Row {
        name: "v3_cse_op1_only",
        owner: "S138P",
        dets: &[d("tr_v3", "fold_cse_forwarding")],
    },
    Row {
        name: "v3_snap_merge_guard_ignored",
        owner: "S138P",
        dets: &[d("tr_v3", "snapshot_merge_and_skip")],
    },
    Row {
        name: "v3_spill_store_skip",
        owner: "S138P",
        dets: &[d("tr_v3", "asm_spills_restore")],
    },
    Row {
        name: "v3_writeback_skip",
        owner: "S140I",
        dets: &[d("tr_v3_run", "v3_frameless_loops")],
    },
    Row {
        name: "v3_frame_slot_off",
        owner: "S140I",
        dets: &[d("tr_v3_run", "v3_frames_and_exits")],
    },
    Row {
        name: "v3_room_ci_skip",
        owner: "S140I",
        dets: &[d("tr_v3_run", "v3_fresh_coroutine_frames")],
    },
    Row {
        name: "v3_tail_args_swap",
        owner: "S141C",
        dets: &[d("tr_v3_run", "v3_calls")],
    },
    Row {
        name: "v3_nres_fill_skip",
        owner: "S141C",
        dets: &[d("tr_v3_run", "v3_calls")],
    },
    Row {
        name: "v3_minmax_swap",
        owner: "S141C",
        dets: &[d("tr_v3_run", "v3_calls")],
    },
    Row {
        name: "v3_imod_sign",
        owner: "S141C",
        dets: &[d("tr_v3_run", "v3_ops")],
    },
    Row {
        name: "v3_newindex_unguarded",
        owner: "S141C",
        dets: &[d("tr_v3_run", "v3_stores")],
    },
    Row {
        name: "v3_top_exit_none",
        owner: "S141C",
        dets: &[d("tr_v3_run", "v3_calls")],
    },
    Row {
        name: "v3_link_no_writeback",
        owner: "S141C",
        dets: &[d("tr_v3_run", "v3_sides")],
    },
    Row {
        name: "v3_tinsert_key_off",
        owner: "S142C",
        dets: &[d("tr_v3_run", "v3_lib_calls")],
    },
    Row {
        name: "fkey_memo_bits_ignored",
        owner: "S136G",
        dets: &[d("tr_core", "s136g_rec_memos")],
    },
    Row {
        name: "kint_memo_value_ignored",
        owner: "S136G",
        dets: &[d("tr_core", "s136g_rec_memos")],
    },
    Row {
        name: "skcover_walk_first_only",
        owner: "S136G",
        dets: &[d("tr_core", "s136g_rec_memos")],
    },
    Row {
        name: "rfwd_hrefk_fast_dyn",
        owner: "S136G",
        dets: &[d("tr_core", "s136g_rec_memos")],
    },
    Row {
        name: "cmp0_test_reg",
        owner: "S132F",
        dets: &[d("tr_core", "s113_be2_programs")],
    },
    Row {
        name: "relax_disp_from_start",
        owner: "S132F",
        dets: &[d("tr_core", "s123f_cold_programs")],
    },
    Row {
        name: "v3_loop_phi_drop",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_loop_snap_nofallback",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_phi_share_always",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_livein_reload_skip",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_dce_snap_ignored",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_istub_const_trunc",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_istub_pri_tag_skip",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_tail_undo_off",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_bh_fixup_bias_skip",
        owner: "S141L",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "v3_call_phi_evict",
        owner: "S143I",
        dets: &[d("tr_v3_run", "v3_loop_calls")],
    },
    Row {
        name: "v3_farr_guard_skip",
        owner: "S143F",
        dets: &[d("tr_v3_run", "v3_float_arrays")],
    },
    Row {
        name: "v3_aloadf_nan_skip",
        owner: "S143F",
        dets: &[d("tr_v3_run", "v3_float_arrays")],
    },
    Row {
        name: "v3_fclr_skip",
        owner: "S143F",
        dets: &[d("tr_v3_run", "v3_array_stores")],
    },
    Row {
        name: "v3_tbar_skip",
        owner: "S143F",
        dets: &[d("tr_v3_run", "v3_array_stores")],
    },
    Row {
        name: "v3_alias_ofs_any",
        owner: "S143F",
        dets: &[d("tr_v3_run", "v3_array_stores")],
    },
    Row {
        name: "v3_needsnap_skip",
        owner: "S143F",
        dets: &[d("tr_v3_run", "v3_array_stores")],
    },
    Row {
        name: "v3_lzexit_kbits_off",
        owner: "S143F",
        dets: &[d("tr_v3_run", "v3_loop_pass")],
    },
    Row {
        name: "tbardedupe_any_value",
        owner: "S151B",
        dets: &[d("tr_core", "s151b_tbardedupe_count")],
    },
    Row {
        name: "tbardedupe_across_poll",
        owner: "S151B",
        dets: &[d("tr_core", "s151b_tbardedupe_count")],
    },
    Row {
        name: "arefhoist_any_index",
        owner: "S151B",
        dets: &[d("tr_core", "s151b_arefhoist_programs")],
    },
    Row {
        name: "tnew_arr_drops_hash",
        owner: "S172AG",
        dets: &[d("tr_class_a", "tnew_exits_exactly_when_a_step_would_be_due")],
    },
    Row {
        name: "sinkside3_off",
        owner: "191AZ",
        dets: &[d("tr_core", "z191_resink_ends_programs")],
    },
    Row {
        name: "sinkside3_seg_off",
        owner: "191AZ",
        dets: &[d("tr_core", "z191_resink_ends_programs")],
    },
    Row {
        name: "resink_room_entry_fail",
        owner: "202BK",
        dets: &[
            d("tr_core", "lz_side_entry_programs"),
            d("tr_core", "z202_resink_room_programs"),
        ],
    },
];

/// Section 111A-L: mutants of the float arrays, a build knob (cargo feature `farr`, 5.5): a run without it skips them
/// (`rn_core::table::BITFARR == 0`: no table has the bit, the sites are inert).
#[cfg_attr(not(all(feature = "tr_mutants", not(miri))), allow(dead_code))]
const FARR_ONLY: &[&str] = &[
    // section 154G: the NaN cold path of a float-array load and the displacement of its tag byte; no `ALOAD` carries `ALOAD_FARR` without
    // the float-array bit
    "ivr_cold_c0",
    "ivr_cold_no_neg",
    "farr_nan_skip",
    "farr_chk_skip",
    "farr_clear_skip",
    "farr_chk_stale",
    "farr_chk_hoist_any",
    "farr_nil_payload_skip",
    "farr_fill_skip",
    "farr_core_clear_skip",
    "farr_grant_noscan",
    "farrdup_across_call",
    "farrdup_load_any",
    "v3_farr_guard_skip",
    "v3_aloadf_nan_skip",
    "v3_fclr_skip",
    // section L1: the inline read of an external string's bytes; no Lua or C API path of the 5.4 build creates an external string
    // (`Heap::new_str_from_vec` copies there and there is no `lua_pushexternalstring`)
    "bytext_inline_read",
    // section 131B.1: the site decides only in a function-entry family's side recording after a `RETF` pop, and 5.4's `retf` refuses every
    // such pop unless `inner_ret` asks for it (`innerlink` bit 1, off by default): no recording of the 5.4 `tr_core` run reaches it, and no
    // program tried with `innerlink=2` / `3` shows a difference (unobserved there, not proven impossible)
    "retf_caller_unroll",
];

/// Mutants whose injection site exists only under `--cfg rustynail_lua54` (the 5.5 run skips them).
#[cfg_attr(not(all(feature = "tr_mutants", not(miri))), allow(dead_code))]
const V54_ONLY: &[&str] = &[
    "atouch_skip",
    "atouch_hoisted",
    "atouch_guard_skip",
    "tlen_search54_bound_skip",
    "forloop54_no_ctl_copy",
    "alimit_touch",
    "tfor54_no_ctl_copy",
    "ctl_alias_no_guard",
];

/// Mutants whose injection site is compiled out of the 5.4 build (N7: the end of a traversal is recorded on 5.5 only; the 5.4 run skips them).
#[cfg_attr(not(all(feature = "tr_mutants", not(miri))), allow(dead_code))]
const V55_ONLY: &[&str] = &[
    // section 111A-T: co-allocated tables and the inline `TNEW` are 5.5 only (the 5.4 prefix of small hash parts is 8 bytes)
    "coalloc_free_hdr",
    "coalloc_moveout_count",
    "coalloc_lastfree_off",
    "mattpl_val_order",
    "mattpl_never",
    "tnewinl_never",
    "tnewinl_no_gc_check",
    "tnewinl_count_skip",
    "tnewinl_node_stale",
    "tnewinl_empty_node",
    "tnewinl_arr_hint_skip",
    "tnewinl_arr_cap_exact",
    "fastemit_tnew_class",
    "fastemit_tnew_label",
    "fastemit_tnew_hdr",
    "fastemit_tnew_save",
    // section 111A-L (`farr`): the float-array bit is bit 7 of the table flags, `BITRAS` on 5.4
    "farr_nan_skip",
    "farr_chk_skip",
    "farr_clear_skip",
    "farr_chk_stale",
    "farr_chk_hoist_any",
    "farr_nil_payload_skip",
    "farr_fill_skip",
    "farr_core_clear_skip",
    "farr_grant_noscan",
    "farrdup_across_call",
    "farrdup_load_any",
    // section 110.4: no loop of the detector program carries a value in a spill slot on 5.4
    "cloopsp_never",
    "lazyloop_retf_ok",
    // section 89.1: the lazy RETF is a RETF (inert on 5.4)
    "lzretf_root_pops",
    "lzretf_alt_refund_off",
    "lzretf_alt_snap_refund",
    "gfor_end_meta_skip",
    "gfor_end_guard_skip",
    "gfor_end_always",
    "tnext_key_site_type",
    // 5.5 only: the inline `rawlen(t)` of a table (the 5.4 template jumps to the slow path) and the `asize` bounds of the 5.5 inline `#t` (the 5.4 one is a
    // separate template, `l54`); their sites are not reached on 5.4 (the 5.4 runner of the gate run showed them as survivors)
    "t1i_rawlen_next_skip",
    "tlen_inline_zero_bound_skip",
    // RETF (BUNDLE-N, return-through-a-frame traces) is inert on 5.4 by design (no RETF trace is ever installed there: the detectors
    // `nr_retf_traces_are_installed` / `nr_n3_programs` assert RETF traces and pass on 5.4 with the mutant active, which is the 5.4 runner's
    // result for exactly these twelve; the other eleven `retf_*` rows are caught by the unit tests `tr_asm` / `tr_ir` / `tr_exit` / `tr_policy`
    // on both versions and stay in the run)
    "retf_slot_remap_off",
    "retf_results_dest_off",
    "retf_multret_top_unmapped",
    "retf_root_func_stale",
    "retf_ci_stays",
    "retf_known_unshifted",
    "retf_func_ref_stale",
    "retf_model_func_stale",
    "retf_entry_hoist",
    "retf_entry_checks_past",
    "retf_untraced_aborts",
    "retf_second_return_aborts",
    // (CP1L: its detector asserts a RETF trace over a lazy caller, which 5.4 never installs)
    "retf_lazy_caller_ok", // section 86.1 (TAILF): only after a `RETF`, which 5.4 never installs
    "tailf_args_unshifted",
    "tailf_seg_proto_stale",
    "tailf_func_ref_stale",
    "tailf_func_store_skip",
    "tailf_kcache_skip",
    "tailf_cist_tail_skip",
    // section 101.1 (`tailf0`): TAILF and the pops are inert on 5.4
    "tailf0_never",
    "tailf0_code_by_pops",
    "tailnat0_never",
    // section 140I: the v3 core is inert on 5.4 (its numeric `for` is the 5.5 layout)
    "v3_writeback_skip",
    "v3_frame_slot_off",
    "v3_room_ci_skip",
    "v3_tail_args_swap",
    "v3_nres_fill_skip",
    "v3_minmax_swap",
    "v3_imod_sign",
    "v3_newindex_unguarded",
    "v3_top_exit_none",
    "v3_link_no_writeback",
    "v3_tinsert_key_off",
    "v3_loop_phi_drop",
    "v3_loop_snap_nofallback",
    "v3_phi_share_always",
    "v3_livein_reload_skip",
    "v3_dce_snap_ignored",
    "v3_istub_const_trunc",
    "v3_istub_pri_tag_skip",
    "v3_tail_undo_off",
    "v3_bh_fixup_bias_skip",
    "v3_call_phi_evict",
    "v3_farr_guard_skip",
    "v3_aloadf_nan_skip",
    "v3_fclr_skip",
    "v3_tbar_skip",
    "v3_alias_ofs_any",
    "v3_needsnap_skip",
    "v3_lzexit_kbits_off",
];

/// Mutants that are equivalent since the same-table `table.move` pre-reads its source elements (BUNDLE-VA): the order of the stores no longer changes any value
/// (it was the order of reads and stores that made an overlapping move wrong), and the table layout after the call is the same in both orders for every
/// shape tried (array part growth by rehash gives the same final sizes). Both the 5.5 and the 5.4 runner show it as a survivor.
#[cfg_attr(not(all(feature = "tr_mutants", not(miri))), allow(dead_code))]
const EQUIVALENT: &[&str] = &["tmove_order_flip"];

// ---- consistency of the table with the registry (pure) ---------------------------------------------------------------------------

#[test]
fn table_covers_the_registry_exactly_once() {
    let mut seen = BTreeSet::new();
    for r in TABLE {
        assert!(
            NAMES.contains(&r.name),
            "row {} is not a registered mutant",
            r.name
        );
        assert!(seen.insert(r.name), "row {} appears twice", r.name);
    }
    for n in NAMES {
        assert!(
            seen.contains(n),
            "registered mutant {n} has no row in TABLE (tests/tr_mutants.rs): add its detecting test"
        );
    }
    // the table is in registry order (a diff against the document stays readable)
    let order: Vec<&str> = TABLE.iter().map(|r| r.name).collect();
    assert_eq!(
        order,
        NAMES.to_vec(),
        "TABLE is in the order of mutants::NAMES"
    );
}

// ---- the runner ---------------------------------------------------------------------------------------------------------------

#[cfg(all(feature = "tr_mutants", not(miri)))]
mod runner {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const HAVE_ORACLE: bool = cfg!(feature = "t15_oracle");

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repo root")
    }

    /// Is the injection site of `name` there? `mutants::active("name")` somewhere under `src` (outside the registry
    /// file), or, for the two rn-core mutants, the forwarding call of `apply_vm_mutants`.
    pub fn injected(name: &str) -> bool {
        fn scan(dir: &Path, pat: &str, skip: &str, out: &mut bool) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    scan(&p, pat, skip, out);
                } else if p.extension().is_some_and(|x| x == "rs")
                    && p.file_name().is_some_and(|f| f != skip)
                {
                    if let Ok(s) = std::fs::read_to_string(&p) {
                        if s.contains(pat) {
                            *out = true;
                        }
                    }
                }
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = false;
        scan(
            &src, // (all of src: the R1 mutants are injected in rt.rs, outside src/tr)
            &format!("active(\"{name}\")"),
            "mutants.rs",
            &mut found,
        );
        if !found {
            // the recompile accounting mutants go through the wrapper `rt::vbytes_mutant("name")` (`active` itself needs the `trace` feature)
            scan(
                &src,
                &format!("vbytes_mutant(\"{name}\")"),
                "mutants.rs",
                &mut found,
            );
        }
        if !found {
            // rn-core mutants: `apply_vm_mutants` forwards `active("name")` (inside mutants.rs)
            if let Ok(s) = std::fs::read_to_string(src.join("tr/mutants.rs")) {
                let call = format!("(active(\"{name}\"))");
                found = s.contains(&call);
            }
        }
        found
    }

    fn features() -> String {
        let mut f = String::from("tr_mutants");
        if HAVE_ORACLE {
            f.push_str(",t15_oracle");
        }
        // section 111A-L: the detectors of the float-array mutants need the build knob this binary was built with
        if cfg!(feature = "farr") {
            f.push_str(",farr");
        }
        f
    }

    /// Builds the test target `bin` (same features and profile as this binary) and returns its executable.
    fn build(bin: &str) -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let release = exe.components().any(|c| c.as_os_str() == "release");
        let mut cmd = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
        cmd.current_dir(root())
            .args([
                "test",
                "-p",
                "rn-jit",
                "--features",
                &features(),
                "--test",
                bin,
            ])
            .args(["--no-run", "--message-format=json"])
            .env(
                "CARGO_BUILD_JOBS",
                env_num("TR_MUT_BUILD_JOBS", 4).to_string(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if release {
            cmd.arg("--release");
        }
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for l in text.lines() {
            if l.contains("\"reason\":\"compiler-artifact\"")
                && l.contains(&format!("\"name\":\"{bin}\""))
                && l.contains("\"test\":true")
            {
                let k = l.find("\"executable\":\"")? + "\"executable\":\"".len();
                let end = l[k..].find('"')? + k;
                return Some(PathBuf::from(&l[k..end]));
            }
        }
        None
    }

    /// `(binary, test, env)` of a baseline run.
    type BaseKey = (
        &'static str,
        &'static str,
        &'static [(&'static str, &'static str)],
    );

    #[derive(Clone, Debug)]
    enum Res {
        Pass,
        /// Failed, crashed or timed out; the tail of the output.
        Fail(String),
        /// The test does not exist in this build ("running 0 tests").
        Absent,
    }

    fn env_num(k: &str, default: u64) -> u64 {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    /// Caps the address space of the child about to be spawned (`RLIMIT_AS`, `mb` MiB; 0: no cap).
    fn cap_memory(cmd: &mut Command, mb: u64) {
        if mb == 0 {
            return;
        }
        // SAFETY: the closure runs in the forked child before `exec` and only calls `setrlimit`, which is async-signal-safe
        // (no allocation, no locks); it captures a `u64` by value.
        unsafe {
            cmd.pre_exec(move || {
                let l = libc::rlimit {
                    rlim_cur: mb << 20,
                    rlim_max: mb << 20,
                };
                libc::setrlimit(libc::RLIMIT_AS, &l);
                Ok(())
            });
        }
    }

    fn run_one(exe: &Path, d: &Det, mutant: &str) -> Res {
        let mut cmd = Command::new(exe);
        // the test binary itself is small; its job children (tr_core) get their own cap, TR_CORE_MEM_MB, from the
        // environment below (a mutated trace can allocate without bound)
        cap_memory(&mut cmd, env_num("TR_MUT_MEM_MB", 4096));
        cmd.env(
            "TR_CORE_MEM_MB",
            env_num("TR_CORE_MEM_MB", 2048).to_string(),
        );
        if d.test == "*" {
            cmd.args(["--skip", "mutants_are_caught", "--test-threads=1"]);
        } else {
            cmd.args(["--exact", d.test, "--test-threads=1"]);
        }
        cmd.env("RUSTYNAIL_JIT_MUT", mutant)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own process group: the test binary starts child processes of its own (a mutated trace may loop
            // forever), and killing only the binary used to leave them running for hours, holding the pipes open.
            .process_group(0);
        for (k, v) in d.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn");
        let pgid = child.id() as libc::pid_t;
        // SAFETY: `kill` takes plain integers; `-pgid` addresses the process group made by `process_group(0)` above.
        let kill_group = || unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        };
        let mut so = child.stdout.take().unwrap();
        let mut se = child.stderr.take().unwrap();
        let h1 = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut so, &mut s);
            s
        });
        let h2 = std::thread::spawn(move || {
            let mut s = Vec::new();
            let _ = std::io::Read::read_to_end(&mut se, &mut s);
            String::from_utf8_lossy(&s).into_owned()
        });
        let limit = Duration::from_secs(
            std::env::var("TR_MUT_TIMEOUT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(if mutant.is_empty() { 900 } else { 300 }),
        );
        let t0 = Instant::now();
        let mut timed_out = false;
        let status = loop {
            match child.try_wait().expect("wait") {
                Some(s) => break s,
                None if t0.elapsed() > limit => {
                    kill_group();
                    let _ = child.kill();
                    timed_out = true;
                    break child.wait().expect("wait");
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        // Whatever the test binary left behind (children of a mutated run) dies with it.
        kill_group();
        let (so, se) = (h1.join().unwrap(), h2.join().unwrap());
        if status.success() && !timed_out {
            if so.contains("running 0 tests") || !so.contains(" passed") || so.contains(" 0 passed")
            {
                return Res::Absent;
            }
            return Res::Pass;
        }
        let tail = |s: &str| {
            let v: Vec<&str> = s.lines().collect();
            v[v.len().saturating_sub(14)..].join("\n")
        };
        Res::Fail(format!(
            "{}{}{}",
            if timed_out { "TIMEOUT\n" } else { "" },
            tail(&so),
            tail(&se)
        ))
    }

    /// Runs `f` over `jobs` on `TR_MUT_JOBS` worker threads (default 2: every job is a test binary that runs worker
    /// processes of its own), results in job order.
    fn pool<T: Send + Sync, R: Send>(jobs: Vec<T>, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
        let n = env_num("TR_MUT_JOBS", 2).max(1) as usize;
        let queue = Mutex::new(jobs.iter().enumerate().rev().collect::<Vec<_>>());
        let out = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..n {
                s.spawn(|| loop {
                    let next = queue.lock().unwrap().pop();
                    let Some((i, j)) = next else { break };
                    let r = f(j);
                    out.lock().unwrap().push((i, r));
                });
            }
        });
        let mut v = out.into_inner().unwrap();
        v.sort_by_key(|x| x.0);
        v.into_iter().map(|x| x.1).collect()
    }

    #[test]
    fn every_registered_mutant_is_caught() {
        // TR_MUT_ONLY=a,b: only the mutants whose name contains one of the comma-separated substrings
        let only = std::env::var("TR_MUT_ONLY").ok();
        let strict = std::env::var("TR_MUT_STRICT").is_ok();
        let verbose = std::env::var("TR_MUT_V").is_ok();
        // TR_MUT_SKIP=a,b: leaves out the mutants whose name contains one of the substrings
        let skip: Vec<String> = std::env::var("TR_MUT_SKIP")
            .map(|v| {
                v.split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        // TR_MUT_SHARD=i/n: only the rows whose TABLE index is i modulo n (all n shards together run every mutant)
        let shard: Option<(usize, usize)> = std::env::var("TR_MUT_SHARD").ok().and_then(|v| {
            let (i, n) = v.split_once('/')?;
            let (i, n): (usize, usize) = (i.parse().ok()?, n.parse().ok()?);
            (n > 0 && i < n).then_some((i, n))
        });
        // TR_MUT_RESULTS=file: one line per finished mutant (`name<TAB>caught|SURVIVED<TAB>detail`), appended as
        // they finish; with TR_MUT_RESUME=1 the mutants already recorded as caught in it are not run again
        let results_path = std::env::var("TR_MUT_RESULTS").ok();
        let done: BTreeSet<String> = match (&results_path, std::env::var("TR_MUT_RESUME").is_ok()) {
            (Some(f), true) => std::fs::read_to_string(f)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    let mut it = l.split('\t');
                    let (n, st) = (it.next()?, it.next()?);
                    (st == "caught").then(|| n.to_string())
                })
                .collect(),
            _ => BTreeSet::new(),
        };
        let rows: Vec<&Row> = TABLE
            .iter()
            .enumerate()
            .filter(|(i, _)| shard.is_none_or(|(k, n)| i % n == k))
            .map(|(_, r)| r)
            .filter(|r| !done.contains(r.name))
            .filter(|r| {
                only.as_ref()
                    .is_none_or(|o| o.split(',').any(|w| r.name.contains(w)))
            })
            .filter(|r| !skip.iter().any(|s| r.name.contains(s.as_str())))
            .collect();

        // 1. which rows take part, and which binaries they need
        let mut problems: Vec<String> = Vec::new();
        let mut not_injected: Vec<(&str, &str)> = Vec::new();
        let mut needs_oracle: Vec<&str> = Vec::new();
        let mut active: Vec<(&Row, Vec<&Det>, Vec<&Det>)> = Vec::new(); // row, runnable, unavailable
        for r in &rows {
            if !cfg!(rustynail_lua54) && V54_ONLY.contains(&r.name) {
                continue; // a 5.4 mutant: its injection site is compiled out of the 5.5 build (F7a)
            }
            if EQUIVALENT.contains(&r.name) {
                continue; // see `EQUIVALENT`
            }
            if cfg!(rustynail_lua54) && V55_ONLY.contains(&r.name) {
                continue; // a 5.5 mutant (N7): its site is not reached on 5.4
            }
            if rn_core::table::BITFARR == 0 && FARR_ONLY.contains(&r.name) {
                continue; // section 111A-L: a float-array mutant in a build without the `farr` feature
            }
            if !injected(r.name) {
                not_injected.push((r.name, r.owner));
                if strict {
                    problems.push(format!("{}: not injected yet (owner {})", r.name, r.owner));
                }
                continue;
            }
            if r.dets.is_empty() {
                problems.push(format!(
                    "{}: injected but TABLE names no detecting test (owner {})",
                    r.name, r.owner
                ));
                continue;
            }
            let (run, skip): (Vec<&Det>, Vec<&Det>) = r
                .dets
                .iter()
                .partition(|d| d.need == Need::Plain || HAVE_ORACLE);
            if run.is_empty() {
                // (a build without the oracle cannot run them; the F9 gate and the acceptance run have the feature)
                needs_oracle.push(r.name);
                if strict {
                    problems.push(format!(
                        "{}: all its detecting tests need the feature t15_oracle (run with --features tr_mutants,t15_oracle)",
                        r.name
                    ));
                }
                continue;
            }
            active.push((r, run, skip));
        }

        // 2. build the test binaries
        let bins: BTreeSet<&str> = active
            .iter()
            .flat_map(|(_, run, _)| run.iter().map(|d| d.bin))
            .collect();
        let mut exes: BTreeMap<&str, PathBuf> = BTreeMap::new();
        for b in &bins {
            match build(b) {
                Some(p) => {
                    exes.insert(*b, p);
                }
                None => problems.push(format!("test binary {b} could not be built")),
            }
        }

        // 3. baselines: every distinct (binary, test, env) passes without a mutant
        let mut base_keys: Vec<BaseKey> = Vec::new();
        for (_, run, _) in &active {
            for d in run {
                let k = (d.bin, d.test, d.env);
                if exes.contains_key(d.bin) && !base_keys.contains(&k) {
                    base_keys.push(k);
                }
            }
        }
        let base = pool(base_keys.clone(), |(bin, test, env)| {
            run_one(
                &exes[bin],
                &Det {
                    bin,
                    test,
                    need: Need::Plain,
                    env,
                },
                "",
            )
        });
        let mut base_ok: BTreeSet<(&str, &str)> = BTreeSet::new();
        for ((bin, test, _), r) in base_keys.iter().zip(&base) {
            match r {
                Res::Pass => {
                    base_ok.insert((*bin, *test));
                }
                Res::Absent => {
                    problems.push(format!("baseline {bin}::{test}: the test does not exist"))
                }
                Res::Fail(t) => problems.push(format!(
                    "baseline {bin}::{test} FAILED without a mutant:\n{t}"
                )),
            }
        }

        // 4. every mutant against its tests (one pool unit per mutant, so a finished mutant is reported and recorded
        // at once: a long run can be interrupted and resumed with TR_MUT_RESUME=1)
        let units: Vec<(&Row, Vec<&Det>)> = active
            .iter()
            .map(|(r, run, _)| {
                (
                    *r,
                    run.iter()
                        .copied()
                        .filter(|d| base_ok.contains(&(d.bin, d.test)))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        let record = Mutex::new(());
        // TR_MUT_ORDER=file ("name<TAB>seconds" lines): the longest mutants start first, so
        // that a slow mutant never starts last and ends the run alone (scheduling only: the same units run; unknown names go first).
        let mut units = units;
        if let Ok(f) = std::env::var("TR_MUT_ORDER") {
            let secs: BTreeMap<String, f64> = std::fs::read_to_string(f)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    let mut it = l.split('\t');
                    let n = it.next()?.to_string();
                    let t = it.next()?.parse::<f64>().ok()?;
                    Some((n, t))
                })
                .collect();
            units.sort_by(|a, b| {
                let ta = secs.get(a.0.name).copied().unwrap_or(f64::MAX);
                let tb = secs.get(b.0.name).copied().unwrap_or(f64::MAX);
                tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        let ures = pool(units.clone(), |(r, dets)| {
            let started = std::time::Instant::now();
            // TR_MUT_STOP_AT_FIRST=1 (opt-in, off by default): the remaining detecting tests of a mutant are not run once one has failed.
            // The verdict (caught) is the same; the report no longer lists which of the other tests also catch it ("not by ...").
            let stop_at_first = std::env::var("TR_MUT_STOP_AT_FIRST").is_ok();
            let mut rs: Vec<(String, Res)> = Vec::new();
            for d in dets.iter() {
                let x = run_one(&exes[d.bin], d, r.name);
                let failed = matches!(x, Res::Fail(_));
                rs.push((format!("{}::{}", d.bin, d.test), x));
                if stop_at_first && failed {
                    break;
                }
            }
            let by: Vec<&str> = rs
                .iter()
                .filter(|(_, x)| matches!(x, Res::Fail(_)))
                .map(|(t, _)| t.as_str())
                .collect();
            let (state, detail) = if by.is_empty() {
                (
                    "SURVIVED",
                    rs.iter()
                        .map(|x| x.0.as_str())
                        .collect::<Vec<_>>()
                        .join(","),
                )
            } else {
                ("caught", by.join(","))
            };
            let _g = record.lock().unwrap();
            eprintln!("[tr_mutants] done {:<26} {state} {detail}", r.name);
            if let Some(f) = &results_path {
                use std::io::Write;
                if let Ok(mut fh) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(f)
                {
                    let _ = writeln!(
                        fh,
                        "{}\t{state}\t{detail}\t{:.1}",
                        r.name,
                        started.elapsed().as_secs_f64()
                    );
                }
            }
            rs
        });
        let mut by_mutant: BTreeMap<&str, Vec<(String, Res)>> = BTreeMap::new();
        for ((r, _), rs) in units.iter().zip(ures) {
            by_mutant.insert(r.name, rs);
        }

        // 5. the table of results
        eprintln!("\n[tr_mutants] {:<26} {:<8} result", "mutant", "owner");
        let (mut caught, mut missed) = (0, 0);
        for (r, _, skipped) in &active {
            let rs = by_mutant.get(r.name).cloned().unwrap_or_default();
            let by: Vec<&str> = rs
                .iter()
                .filter(|(_, x)| matches!(x, Res::Fail(_)))
                .map(|(t, _)| t.as_str())
                .collect();
            let not_by: Vec<&str> = rs
                .iter()
                .filter(|(_, x)| !matches!(x, Res::Fail(_)))
                .map(|(t, _)| t.as_str())
                .collect();
            if by.is_empty() {
                missed += 1;
                eprintln!(
                    "[tr_mutants] {:<26} {:<8} NOT CAUGHT (passed: {})",
                    r.name,
                    r.owner,
                    not_by.join(", ")
                );
                problems.push(format!(
                    "{}: NOT caught by any of {}",
                    r.name,
                    r.dets
                        .iter()
                        .map(|d| format!("{}::{}", d.bin, d.test))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                if verbose {
                    for (t, x) in &rs {
                        eprintln!("    {t}: {x:?}");
                    }
                }
            } else {
                caught += 1;
                eprintln!(
                    "[tr_mutants] {:<26} {:<8} caught by {}{}{}",
                    r.name,
                    r.owner,
                    by.join(", "),
                    if not_by.is_empty() {
                        String::new()
                    } else {
                        format!("; not by {}", not_by.join(", "))
                    },
                    if skipped.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "; skipped without t15_oracle: {}",
                            skipped
                                .iter()
                                .map(|d| d.test)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    }
                );
            }
        }
        for n in &needs_oracle {
            eprintln!("[tr_mutants] {n:<26} skipped: every detecting test needs t15_oracle");
        }
        for (n, own) in &not_injected {
            eprintln!("[tr_mutants] {n:<26} {own:<8} not injected yet");
        }
        eprintln!(
            "[tr_mutants] shard {:?}, {} previously recorded as caught (TR_MUT_RESUME) and left out",
            shard,
            done.len()
        );
        eprintln!(
            "[tr_mutants] {} registered: {caught} caught, {missed} NOT caught, {} not injected yet (owners: {})",
            rows.len(),
            not_injected.len(),
            {
                let mut o: Vec<&str> = not_injected.iter().map(|x| x.1).collect();
                o.sort_unstable();
                o.dedup();
                o.join(" ")
            }
        );
        assert!(
            problems.is_empty(),
            "mutant runner problems:\n{}",
            problems.join("\n")
        );
    }
}
