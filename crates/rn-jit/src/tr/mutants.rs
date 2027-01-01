//! Test-only code mutations of the trace compiler (docs/JIT_TRACE.md 9.7). Each mutant is a deliberate bug that the
//! test suite must detect (the `every_mutant` runner of P8a). P0 freezes the name registry ([`NAMES`]); the injection
//! point of each mutant is written by the task that owns the code it breaks (10.1), and that task's acceptance includes
//! "its mutants are caught by its own tests".
//!
//! They exist only under the cargo feature `tr_mutants` (off by default); without it [`active`] is a constant `false`
//! and the optimiser removes every mutation site, so default code is byte-identical. The active mutants come from
//! `RUSTYNAIL_JIT_MUT=name[,name...]` (read once per process; the variable is shared with `t15::mutants`).
//!
//! Meaning of the names: see the bullet of the same name in 9.7 and the rule it cites (TR numbers).

/// The frozen registry of mutant names (9.7), in the order of the document.
pub const NAMES: &[&str] = &[
    // snapshots, counting, landing labels
    "snap_drop_last",
    "snap_prune_dead",
    "refund_off_by_one",
    "land_pre_mid_swap",
    "budget_no_check",
    "budget_no_store",
    // register allocation and exits
    "phi_skip_move",
    "phi_swap",
    "spill_no_reload",
    "exit_rename_ignored",
    "fcmp_negated",
    // folding, aliasing, forwarding, CSE
    "fold_nan",
    "fold_x_plus_zero",
    "alias_may_as_no",
    "alias_upval_by_index",
    "fwd_across_store",
    "alias_maytable_as_must",
    "cse_across_store",
    "tbar_skip",
    // entry checks, guards, polls
    "entry_no_extent",
    "entry_no_ci_spare",
    "entry_no_typecheck",
    "callee_guard_skip",
    "upval_range_skip",
    "poll_skip",
    // frames, lifetime
    "frame_savedpc_caller_off",
    "frame_nresults_off",
    "dep_edge_skip",
    "flush_in_handler",
    "peel_subst_stale",
    // sinking (F8), inlined frames, hooks, validation, memory accounting
    "sink_escape_ignored",
    "sink_store_order",
    "sink_slots_after_alloc",
    "sink_no_gcstp",
    "popped_frame_drop",
    "native_room_skip",
    "native_ci_skip",
    "hooked_head_no_trap",
    "rec_no_validate",
    "phi_before_guard",
    "vbytes_no_credit",
    "vbytes_no_limit_guard",
    // 5.4 (F7a)
    "atouch_skip",
    "atouch_hoisted",
    "atouch_guard_skip",
    "forloop54_no_ctl_copy",
    // v1.3
    "entry_guard_past_store",
    "leave_trap_kept",
    "nonslot_phi_skip",
    "rolled_no_writeback",
    "dep_edge_at_install",
    "cell_stale_version",
    // P4c: exit restore (additive)
    "exit_kcache_wrong",
    "exit_top_off_by_one",
    "exit_th_top_not_written",
    "exit_refund_sign_flipped",
    // P7b: loop optimiser / step guard (additive)
    "bounds_key_no_bound",
    "hdr_op_no_barrier",
    "forloop_step_guard_skip",
    "forloop_step_add_wrong",
    // Q1: parallel-move cycle breaking through V7
    "cycle_stale_xmm",
    // Q2: ineffective-trace rule
    "ineffective_never",
    // Q3: identical-regeneration rule
    "identical_reinstall",
    // F7a: the 5.4 `ATOUCH` assembly (the new array limit is not stored)
    "alimit_touch",
    // F1: hash part (HREFK/HLOAD/HSTORE, field forwarding, metatable flag guards)
    "hrefk_key_skip",
    "hrefk_lsize_skip",
    "hload_typecheck_skip",
    "hstore_oldcheck_skip",
    "hstore_oldcheck_dropped",
    "hstore_tbar_skip",
    "alias_hashtab_as_must",
    "meta_flag_skip",
    "hash_nil_meta_skip",
    // F2a: side traces (exit cells, side recording, count model of a mid-block start, link, family lifetime)
    "side_budget_no_rem",
    "side_start_refund",
    "side_known_all",
    "side_known_unmod_all",
    "tagskip_all",
    "tagskip_nil",
    "tagskip_entry_fail",
    "link2_sig_ignored",
    "link2_cell_stale_after_flush",
    "entry2_skip_entry_ok",
    "entry2_no_poll",
    "exit_cell_ignored",
    "side_cell_stale",
    "side_family_flush_skip",
    "side_link_no_poll",
    "side_link_no_store",
    "side_interp_no_rem",
    "side_maxside_ignored",
    "flush_keeps_cells",
    "ineffective_pct_ignored",
    "prelude_never",
    "prelude_no_chain",
    "side_short_ignored",
    // F2b: linking (nest roots, waiting side exits, ...)
    "nest_link_never",
    "side_untraced_retry",
    "side_forloop_end_abort",
    "forprep_step_guard_skip",
    "frame_link_never",
    "frame_link_cell_ignored",
    "stitch_never",
    // F3: class-A helpers (TNEW, NEWREF, TLEN, SETLIST): helper contract, guards, model sync, optimiser kills
    "tnew_no_gc_check",
    "tnew_bytes_small",
    "newref_present_ok",
    "tnew_ne_guard_skip",
    "newref_ne_guard_skip",
    "newref_no_newindex_guard",
    "tlen_meta_skip",
    "newref_model_stale",
    "newref_header_safe",
    // F5: policy integration with J4 (TR19/TR19b)
    "w_cell_skip",
    "region_wait_stale",
    "close_nest_keep_warm",
    "nest_rule_skip",
    "retired_freed_early",
    "nest_rule_inlined",
    // F3b: generic `for` (ipairs / next), CONCAT, STRTO
    "tfor_callee_guard_skip",
    "tnext_ne_guard_skip",
    "tnext_key_type_skip",
    "snew_no_gc_check",
    "snew_bytes_small",
    "concat_no_gc_check",
    "concat_bytes_small",
    "concat_kind_skip",
    "snew_ne_guard_skip",
    "concat_ne_guard_skip",
    "concat_conv_slot_skip",
    "strto_ne_guard_skip",
    "strto_mode_swap",
    "tfor54_no_ctl_copy",
    "tfor_lua_ret_cost_skip",
    "concat_key_traced",
    // F4: recursion unroll, TAILCALL, multiple results with an explicit `top`
    "tail_flag_skip",
    "exit_top_ignored",
    "exit_top_off_by_one_slot",
    "snap_top_dropped",
    "top_count_off",
    "unroll_off_by_one",
    "tail_args_not_moved",
    "tail_nil_fill_skip",
    // S0: allocation sinking and the TR3b writeback
    "sink_vbytes_zero",
    "sink_no_uncharge",
    "wb_loaded_slot_stored",
    // F8: a failed allocation while materialising raises the memory error (TR29.3); the recorder watches the tables it records
    "sink_mem_error_dropped",
    "rec_no_watch",
    // P-A: `__index` chains in traces (absent-key proof, metatable and `__index` guards, end-of-chain flag guard)
    "hmiss_skip",
    "hmiss_lsize_skip",
    "hmiss_next_skip",
    "hmiss_key_skip",
    "index_mt_null_skip",
    "index_tab_typecheck_skip",
    "index_nilnode_skip",
    "chain_end_skip",
    // P-E: inlined vararg callees (`VARARGPREP` frame layout, `VARARG`, `RETURN` of a vararg frame) and `select`
    "vararg_nextra_off",
    "vararg_room_skip",
    "vararg_orig_not_nilled",
    "vararg_delta_off",
    "vararg_ret_dest",
    "vararg_first_nil",
    "vararg_top_off",
    "select_guard_skip",
    "select_count_off",
    "select_index_off",
    // P-E2: function-entry roots
    "fn_exits_not_pre",
    "fn_ineff_pct_ignored",
    "pack_asize_off",
    "pack_n_off",
    "fn_head_calls_ignored",
    "fn_side_at_return",
    "fn_head_tbc_ignored",
    "fn_short_budget_ignored",
    // P-B: library-call intrinsics (`TOp::Lib`), fast concat, string equality
    "lib_ne_guard_skip",
    "lib_bytes_small",
    "lib_no_gc_check",
    "lib_kind_skip",
    "sub_start_off",
    "byte_plus1_skip",
    "type_closure_unchecked",
    "tostr_meta_skip",
    "tinsert_meta_skip",
    "streq_guard_skip",
    "tlen_str_wide",
    "storm_guard_skip",
    "storm_rule_skip",
    "storm_site_skip",
    // P-F: run-time loop steps (sign guard + variable divisor / literal detection)
    "forloop_step_always_var",
    "forloop_step_always_lit",
    "forprep_step_always_lit",
    "forprep_var_sign_skip",
    "sidemin_default_ignored",
    "forprep_huge_diff_record",
    // P-L: one poll word, memory-form exit counters
    "poll_exit_no_trap",
    "poll_exit_flag_kept",
    "exit_mem_counter_no_divert",
    "exit_mem_counter_no_count",
    // P-N: power-of-two divisors without idiv
    "mod_pow2_mask_k",
    "idiv_pow2_logical",
    // P-X: the landing label of a typed mid-block pc verifies the tags tier 1 assumes there
    "land_type_check_skip",
    // P-V: `s:method` resolved through the constant string metatable
    "strmt_flush_skip",
    // P-M3: native self-recursion
    "rec_push_no_ci_next",
    "rec_push_top_off",
    "rec_push_callstatus_off",
    "rec_push_savedpc_off",
    "rec_ret_site_unchecked",
    "rec_ret_base_off",
    "rec_inner_room_skip",
    // P-O: `pcall` / `xpcall` of a Lua closure as a trace construct
    "pcall_impure_ignored",
    "pcall_shift_off",
    "pcall_ccalls_skip",
    "pcall_room_skip",
    "ccalls_guard_off",
    // BUNDLE-D: `ccalls` (inline C-stack check), `armm` (tier-1 arithmetic metamethod continuation), `sbump2`
    "ccalls_inline_off_by_one",
    "armm_never",
    "armm_count_skip",
    "armm_land_skip",
    "armm_pay_skip",
    "armm_dst_off",
    "stitch_side_empty",
    "fd_room_extent_off",
    "sbump2_never",
    "sbump2_unbounded",
    // BUNDLE-H1: integer keys in the hash part (`HREFV` integer form) and frame cells for function-entry / recursion traces
    "hrefi_mod_size",
    "hrefi_lsize_skip",
    "hashint_nil_meta_skip",
    "hashint_newindex_skip",
    // H1b (CP5): the absent integer-key read in traces (`Rec::int_absent`)
    "iabs_meta_skip",
    "iabs_array_guard_skip",
    "iabs_lsize_skip",
    "fnpromo_kl_keep",
    "fcfn_family_excluded",
    "fcfn_cells_off",
    "fck_ignored",
    "framemin_ignored",
    "sidefwd_off",
    "end_exit_folded",
    // BUNDLE-G2
    "g2_ccalls_no_hoist",
    "rec_inner_first_stale",
    // P-M4: the process default of `recnat`
    "recnat_default_ignored",
    // N2: the bulk element move of `table.insert/remove/move` (rn-core `TableRef::arr_move`)
    "tbl_move_meta_skip",
    // N5: string loads that do not specialise on the short / long variant (the pass relaxes a load whose variant a consumer needs)
    "relaxstr_any_use",
    // N1: upvalues that point into the root frame are recorded as the register access under an identity guard
    "uvslot_guard_skip",
    "uvslot_off_by_one",
    "uvslot_as_cell",
    "uvslot_store_skip",
    // N6: guard-free hash lookup for dynamic short-string keys (`HREFV`)
    "hrefv_chain_stops_early",
    "hrefv_mask_off_by_one",
    "alias_hrefv_as_no",
    "alias_hrefv_key_as_must",
    "hrefv_meta_skip",
    "gfor_pairs_meta_skip",
    "gfor_wrong_iterator",
    "gfor_result_count",
    "gfor_ipairs_start_one",
    "gfor_end_meta_skip",
    "gfor_end_guard_skip",
    "gfor_end_always",
    "tforprep_no_swap",
    "tnext_key_site_type",
    // N3: metamethod function calls (stage 1: arithmetic, unary, `#`, `..`)
    "mm_flag_skip",
    "mm_ctx_off",
    "mm_ncalls_skip",
    "mm_follower_free",
    "mm_result_skip",
    "mm_result_slot_off",
    "mm_mt_null_skip",
    "mm_tm_typecheck_skip",
    "mm_callee_guard_skip",
    "mm_num_mt_skip",
    "mm_absent_skip",
    "mm_ccalls_skip",
    // N3 stage 2: comparison metamethods
    "mm_cond_inverted",
    "mm_eq_raw_skip",
    "mm_eq_absent_skip",
    // N3 stage 3: `__index` / `__newindex` functions, `__call`
    "mm_index_range_skip",
    "mm_index_dummy_skip",
    "mm_newindex_absent_skip",
    "mm_call_shift_off",
    "rawget_str_absent_skip",
    // N3b: `setmetatable` as a recorded intrinsic, `return f(...)` of a native
    "setmt_protect_skip",
    "setmt_gc_skip",
    "setmt_barrier_skip",
    "setmt_result_mt",
    "setmt_model_skip",
    // N3b: allocation exits inside metamethod frames restart the triggering instruction
    "alloc_shallow_impure",
    // R1: the inline `TAILCALL` of tier 1
    "tailfast_args_skip",
    "tailfast_copy_short",
    "tailfast_status_skip",
    // A1: the inline `NEWREF` of a constant key into a table the trace allocated
    "nr_key_skip",
    "nr_next_skip",
    "nr_flags_skip",
    // A1: the inline `setmetatable`
    "smi_gcbit_skip",
    "smi_black_skip",
    "smi_old_skip",
    // the inline `#t` (trace `TLEN` and tier-1 `LEN`): previous-slot / next-slot / dummy-hash / (tier 1) metatable tests
    "tlen_search54_bound_skip",
    "tlen_inline_prev_skip",
    "tlen_inline_next_skip",
    "tlen_inline_dummy_skip",
    "tlen_inline_mt_skip",
    "tlen_inline_hint_skip",
    "tlen_inline_zero_bound_skip",
    // S1: side traces from exits inside inlined frames (virtual frames, cells of frameful exits)
    "frame_side_never",
    "frame_cell_no_test",
    "frame_cell_unwind_skip",
    "fside_rem_root",
    "fside_room_ignored",
    "fside_call_pc_off",
    "fside_nresults_off",
    "fside_tail_dropped",
    "fside_mm_plain",
    "fside_frames_dropped",
    // H2: the inline stub of a frameful exit rebuilds the inlined frames itself
    "fmat_savedpc_caller_off",
    "fmat_top_off_by_one",
    "fmat_nresults_off",
    "fmat_tail_flag_skip",
    "fmat_trap_skip",
    "fmat_th_top_skip",
    "fmat_mask_skip",
    // H3-A: a blacklisted exit keeps being reported to the handler by the frame-materialising stub
    "black_exit_report",
    // H3-G: the per-site sinking policy
    "sink_demote_ignored",
    // H3-F: the 64-bit key compare of HREFK
    "hrefk_key64_hi",
    // M1: tier 1's `k` fast paths, side recordings that stitch at recursion, nil array loads
    "tailfast_close_skip",
    "side_stitch_never",
    "aload_nil_skip",
    "depth_stitch_never",
    // F1: the constant-exponent pow fold, n-ary min/max, the string-length load, the sin helper
    "f1_pow_any",
    "f1_minmax_order",
    "f1_strlen_off",
    "f1_sin_cos_swap",
    "f1_ceil_as_floor",
    // R2: native returns of `RETURN0` / `RETURN1` into call sites that want more results, the caller `top` after a native return,
    // the guard of a `for` loop end that a continuation trace records
    "rec_ret_wanted_unchecked",
    "rec_ret_top_off",
    "rec_ret_cframe_skip",
    "rec_ret_regs_unsaved",
    "rec_loop_end_guard_skip",
    // R2: the room checks a frameful side trace makes itself
    "side_room_check_skip",
    "side_room_meta_full",
    // R2: stores into hash nodes that hold nil: the `__newindex` guard, the metamethod-name exclusion
    "nilstore_newindex_skip",
    "nilstore_meta_name_ok",
    // R2: the process defaults of `recany`, `siderooms`, `nilstore`
    "r2_default_ignored",
    // B2: scaled array addressing, the array-read metatable guard, the known-tag store skip
    "b2arr_no_not",
    "b2arr_off8",
    "b2mt_store",
    "b2tag_alias_keep",
    "b2hk_lea_off",
    // F2: library-call recorders
    "strcmp_lt_as_le",
    // 156I (`strcmpfast`): the short-string fast path answers `<=` like `<`
    "strcmpfast_le_as_lt",
    // 174AI (`regcall` bit 1): the dedicated `<=` register entry answers like `<`
    "strord_le_as_lt",
    "strcmp_guard_skip",
    "getmt_null_skip",
    "getmt_protected_skip",
    "assert_extra_dropped",
    "rawset_tbar_skip",
    "rawset_result_nil",
    "byte_inline_off_by_one",
    "byte_inline_len_skip",
    "byte_range_guard_skip",
    "byte_range_count_off",
    // B1 (`pureb`): the range's `j <= #s` guard is not emitted (a string shorter than `j` gives a `BYTE` of 0, i.e. -1)
    "pureb_len_guard_skip",
    // Section 163V (`bytenopush`): the last result of a `string.byte` range is not moved to its register (it reads nil)
    "bytenopush_lose_last",
    // Section 163V (`bytenopush` bit 2): the `ADD #-1` of an unbiased pure range byte is still an add (the result is one too small)
    "byteunb_lib_only",
    // Section 167Z (`libnopush`): the first result of a recorded library call is not moved to the function slot (the call's value reads nil)
    "libnopush_lose_res",
    // Section 167Z (`prunenil`): the dead collectable entries of the loop state are not renamed to nil in the lazy snapshot path (performance: found by the nil count)
    "prunenil_lazy_skip",
    // Section 171AF (`modk`): the specialised divisor local is not guarded, the float `% 2^k` accepts any constant, loses the sign of a zero, has no `r >= 0` guard
    "modk_guard_off",
    "modk_fmod_any_c",
    "modk_fmod_nosign",
    "modk_fmod_noguard",
    // Section 173AH: a divisor local written by the recorded path (a loop index) is still specialised (the guard fails at every iteration)
    "modk_variant_ok",
    // a hot divisor guard keeps the specialisation and gets side traces like any other exit
    "modk_hot_keep",
    // Section 179AN (`entrytrim`): the memory form of the `entry_ok` count adds 2; the direct zero-bias loop exit is also taken at the end of a chunk with a nonzero bias
    "entrytrim_ok_inc2",
    "entrytrim_direct_with_bias",
    // Section 184AS (`snaplive`): the frame liveness is never asked; the step snapshots keep the slots above their frame; every plain entry of a snapshot with inlined frames is
    // dead; every collectable entry of one is restored as nil
    "snaplive_never",
    "snaplive_step_oframe_off",
    "snaplive_all_dead",
    "snaplive_nil_all",
    // Section 197BF (`peelshare`, `peelabort`): the shared pre-roll keeps the `nidx` flag of the build before; it is shared across another `aidx` setting; the early stop never
    // fires; it also fires where no `nidx` access was made (the late check does not exist there); its bound counts one value more than the body names
    "peelshare_nidx_leak",
    "peelshare_aidx_any",
    "peelabort_never",
    "peelabort_nidx_empty",
    "peelabort_one_more",
    // B2 (`opencall`): the open-result `CALL` defines every register from `A - 2` up
    "opencall_defs_low",
    // S73 (`landfix`): the typed landing labels rewrite the tag of a LIVE known register too (instead of exiting on a mismatch)
    "landfix_live_rewrite",
    // section 75 (`oframe`): the snapshots of an inlined frame drop the slots above the ROOT frame's top (live callee registers)
    "oframe_root_top",
    // section 75 (`oframe`): the arguments of a `CALL` that reach above the frame's top (`__call` shift, native self-call) are dropped too
    "oframe_floor_skip",
    // section 75 (`retfuse`): the fused tail of return site k pops to the frame and cell of site k + 1
    "retfuse_site_next",
    // section 75 (`retfuse`): the region root of a lazy family returns through the tail of the frames above it (no root bookkeeping)
    "retfuse_root_as_nonroot",
    // section 75.7 (`dynunroll`): an inlined `for` with run-time bounds keeps the recorded count as a constant / its skip is not guarded
    "dynunroll_count_const",
    "dynunroll_skip_unguarded",
    // section 75.12 (`mfkeys`): the region check does not verify the other method keys
    "mfkeys_check_skip",
    // section 75.14 (`mfshare`): a later lookup reuses the first lookup of ANY extra key
    "mfshare_any_key",
    // section 79.1 (`chainlive`): the push writeback also leaves out the pushed frame's arguments
    "chainlive_args",
    // section 79.3 (`rootproto`): any callee of the root prototype goes unguarded, not only the root frame's own closure ref
    "rootproto_any_ref",
    // section 79.11 (`selfst`): an array store is dropped whatever value the element holds
    "selfst_any_value",
    // section 151A.1 (`fwdnil`): a nil store is forwarded to a load of any type
    "fwdnil_any_type",
    // section 151A.2 (`dse`): a guard / a may-alias load / a guarded later store / a may-alias store does not end or protect the window of a dead store
    "dse_guard_ignored",
    "dse_load_alias_ignored",
    "dse_may_as_must",
    "dse_guarded_store_kills",
    // section 79.10 (`mfconst`): the region check does not compare the extra methods' values
    "mfconst_check_skip",
    // section 77.3 (`uvk`): writes into read-only variables flush nothing / the closure's identity is not guarded / any upvalue is folded /
    // the collection of a closure held by identity is not reported
    "uvk_flush_skip",
    "uvk_ident_skip",
    "uvk_any_upvalue",
    "uvk_dep_skip",
    // section 77.2: a link takes the guard-free second entry without the proof of the type checks it skips
    "flink_no_proof",
    // section 77.6 (`sloadhome`): a home is given to an `SLOAD` a sunk / function / carried snapshot entry or (bit 1 off) any entry names
    "sloadhome_snap_named",
    // section 77.6: a loop invariant's home slot goes back to the free slots when the scan crosses `LOOP` (another value is then spilled to it)
    "sloadhome_slot_reused",
    // section 77.6: the carry entry of a side trace reads a parent spill slot whose number is a home of this trace from the stack
    "sloadhome_carry_src",
    // section 77.14 (`t1g` bit 2): the flat iterator call takes a closure with three or more parameters (no nil fill)
    "t1g_tflat_params_skip",
    // section 77.14: `top` of the flat iterator call one slot short (a vararg iterator loses its last argument)
    "t1g_tflat_top_short",
    // section 77.15 (`retf` bit 9): a recursive lazy-aware caller is popped into too
    "retf_demote_recursive",
    // section 77.17 (`polyhead`): the polymorphic-head rule never applies
    "polyhead_never",
    // section 82.1 (`pfam`): a family member's fallback cell is the family dispatch stub (a loop through `F_H`)
    "pfam_member_cell_stub",
    // section 82.1: the family dispatch enters a member through its guard-free second entry
    "pfam_guard_free_entry",
    // M1 (rn-std `tmovepre`): `move_presize` ignores holes of the source range
    "tmove_presize_holes",
    // R1 (rn-std `tpop`): the `table.remove(t)` fast path ignores the metatable
    "tpop_meta_skip",
    // 181AP (`tconcat`): a separator of two or more bytes dropped / a nil array element taken as an empty string
    "tconcat_sep_skip",
    "tconcat_hole_skip",
    // 181AP (`convzero`): `x + 0.0` recorded as `x` for any float operand, not only a converted integer (wrong for `-0.0`)
    "convzero_any",
    // S6 (rn-std `gmplus`): `[^%x]+` is scanned as `%x+` by the direct `gmatch` scan
    "gmplus_set_neg_skip",
    "random_range_off",
    // C2: tier-1 comparisons of non-numbers (`jit_cmp`)
    "c2cmp_swap",
    "c2cmp_exit_skip",
    // BUNDLE-B: tier-1 comparisons that call a Lua `__lt` / `__le` / `__eq`
    "mmret_nc_skip",
    "mmret_flag_false",
    "mmcmp_savedpc_skip",
    "c2setupval_barrier_skip",
    // T3: the inline first `__index` level of tier 1
    "t3idx_nil_hit",
    "t3idx_use_mt",
    // BUNDLE-K item B: the inline string `SELF` of tier 1
    // BUNDLE-L: D1 (upvalue barrier, absent-key loads, CONCAT keys)
    "habs_found_ignored",
    "strself_tag_skip",
    "strself_mt_skip",
    "strself_nil_hit",
    // BUNDLE-T1I: the inline built-in calls of tier 1
    "t1i_type_ident_skip",
    "t1i_lcf_ident_skip",
    "t1i_floor_inexact",
    "t1i_minmax_le",
    "t1i_byte_lo_skip",
    "t1i_abs_float_sign",
    "t1i_select_count",
    "t1i_rawlen_next_skip",
    "t1i_sqrt_int_bits",
    "t1i_type_index",
    "t1i_setmt_gc_skip",
    "t1i_setmt_black_skip",
    "t1i_setmt_old_skip",
    "t1i_setmt_arg_skip",
    "t1i_tail_count_extra",
    "t1i_tail_mm_skip",
    "newkey_black_skip",
    "newkey_nil_value",
    "newkey_nonempty_skip",
    "newkey_mt_skip",
    "newkey_flags_skip",
    "newkey_layout_skip",
    "newkey_mainpos_off",
    "newkey_dummy_skip",
    "tailfast_dyn_count_short",
    "tailfast_dyn_top_high",
    "sinkfast_order_reversed",
    "sinkfast_flags_skip",
    "t3_default_ignored",
    "ineff_cover_ignored",
    "typesides_ignored",
    "ineff_hop_never",
    "hop_top_ignored",
    "ineff_persist_never",
    "p2_default_ignored",
    // BUNDLE-1
    "tailhook_ignored",
    "hdrlib_never",
    "hdrlib_table_tlen",
    "hdrlib_setmt",
    "hdrlib_newref",
    "hdrlib_third_stale",
    "hdrlib_sub_always",
    "hdrlib_sub_phi_stale",
    "libsub_lean_args_swapped",
    "tonum_type_guard_skip",
    "tonum_mode_ignored",
    "next_ctl_nil",
    "find_specials_skip",
    "find_end_off",
    "find_init_neg_skip",
    "find_outcome_guard_skip",
    "tfmt_kind_skip",
    "tfmt_fmt_guard_skip",
    "tfmt_args_swap",
    "tfmt_stash_stale",
    "next_callee_guard_skip",
    "wgate_full_rearm",
    "b1_default_ignored",
    // BUNDLE-4
    "nopay_all_types",
    "divmagic_no_sign",
    "divmagic_shift_off",
    "hkfuse_tag_skip",
    // BUNDLE-J1
    "hkfuse_split_never",
    "hkfuse_cold_swap",
    "hkfuse_state_skip",
    "hmiss_key64_hi",
    "eqref_proto64_hi",
    "sinkstub_never",
    "sinkstub_save_skip",
    "sinkstub_err_ignored",
    "sinkstub_frames_never",
    // BUNDLE-5
    "b5_default_ignored",
    "sinkmt_never",
    "sinkmt_gc_guard_skip",
    "sinkmt_no_mt_materialise",
    "sinkside_dead_all",
    // SINK-F
    "sunkframe_cell_nomat",
    "sinkroot_never",
    "sinkroot_default_ignored",
    // BUNDLE-B
    "bb_default_ignored",
    "nilset_flags_skip",
    "nilset_mt_skip",
    "nilset_barrier_skip",
    "nilset_arr_mt_skip",
    "tset_str_tag_skip",
    "tset_int_key_unchecked",
    // BUNDLE-G1
    "tget_nil_hit",
    "tget_tag_skip",
    "g1fmt_fmt_guard_skip",
    "g1fmt_result_fmt",
    "streq_inline_len_diff_eq",
    "streq_inline_tail_ne_eq",
    "streq_inline_tail_eq",
    // BUNDLE-J2
    "deep_never",
    "deep_every_time",
    "deep_limits_ignored",
    "deep_ins_unbounded",
    "deep_default_ignored",
    "deep_hop_rule_kept",
    // DYNMASK: dynamic keys with the node count and node vector read at run time, nil-miss loads, `NEWREF` for absent dynamic stores
    "dynmask_mask_off_by_one",
    "dynmask_cse_merge",
    "dynmask_nil_store",
    "dynmask_nil_meta_skip",
    // BUNDLE-M: C1 (lockstep off: the recorder's own bookkeeping)
    "nr_img_record_skip",
    "light_charge_skip",
    "light_tnew_unregistered",
    // BUNDLE-O: side traces beyond the family cap for hot exits (polymorphic sites)
    "polyside_default_ignored",
    "polywait_ignored",
    "polyframes_ignored",
    // K4: the family guard of side recordings that abort `InnerLoop` inside inlined frames
    "innerside_ignored",
    // BUNDLE-S: `loopany` (unrolled callee loops) default and its side-attempt guard
    "loopany_default_ignored",
    "loopany_guard_never",
    // BUNDLE-P: the loopany guard prunes only the unrolling side traces when the family root unrolled nothing
    "laprune_flushes_root",
    "laprune_never_flushes_sides",
    // C36: `cispare`
    "cispare_never",
    "cispare_flush_anyway",
    // K4: the in-place spare-`CallInfo` repair at the entry of a root
    "rootci_never",
    "rootci_short",
    // CP1: spare `CallInfo` repair at the TR6b check of natively entered frames
    "recci_never",
    "recci_short",
    "recci_lazy_stale",
    "retf_lazy_caller_ok",
    // CP2: frameless side traces without entry room checks when the parent covers them
    "side_nroom_skip",
    // C36: `domtop`
    "dom_never",
    "dom_repeats",
    // C36: `second`
    "second_retry_never",
    "second_retry_repeats",
    "second_identical_never",
    "second_identical_repeats",
    // P3: `chainre`
    "chain_never",
    "chain_unbounded",
    "chain_pass_ignored",
    "chain_gain_ignored",
    // Section 155H: `sidereplace`
    "sidereplace_never",
    "sidereplace_unbounded",
    "sidereplace_sample_ignored",
    "sidereplace_rate_ignored",
    "sidereplace_last_exit_judged",
    "sidereplace_side_parents",
    "sidereplace_recursive",
    // Section 160R: `snapwaste` / `snapneg` / `sidedefer`
    "snapwaste_never",
    "snapwaste_at_cap",
    "snapwaste_side_capped",
    "snapneg_cap_ignored",
    "snapneg_floor_ignored",
    "snapneg_refuse_never",
    "snapneg_note_lost",
    "sidedefer_never",
    "sidedefer_count_ignored",
    "sidedefer_prelude_deferred",
    // Section 169AC: `doomed`
    // section 204BM (`recfast` bit 32): the fresh-`HLOAD` shortcut ignores the filter of `NEWREF` keys (a constructor's field store is not forwarded)
    "recfast_fresh_hload_newref",
    // section 204BM (`recfast` bit 32): the shortcut also takes an `HREFK` that is not the newest instruction (a repeated read: the load is a CSE hit)
    "recfast_fresh_hload_any",
    // section 204BM (`recfast` bit 8): the specialised `GETFIELD` does not tell the model about the value it reads
    "recfast_gf_touch_skip",
    "doomed_cont_never",
    "doomed_side_never",
    "doomed_side_quarter",
    "doomed_fn_never",
    "doomed_fn_early",
    "doomed_fn_straight_ignored",
    "chain_stub_never",
    "chain_stub_no_test",
    "chain_no_rebase",
    "chaindepth_ignored",
    "chaindepth_cover_ignored",
    // P3: `ncallee`
    "ncallee_never",
    "ncallee_without_entry_guard",
    // P2-3: `budsub`, `pollr15`, `fpool`
    "budget_refund_skip",
    "budget_refund_short",
    "poll_r15_disp_off",
    "fpool_bits_off",
    "mul2_any_const",
    "loopdiet_default_ignored",
    // P2 bundle 1: `xregs`
    "xregs_no_reloadk",
    "xregs_rec_r14",
    // R1: `rearm`
    "rearm_never",
    "rearm_warm_credit",
    "rearm_any_head",
    "rearm_tick_reset",
    "rearm_default_ignored",
    // P2 bundle 2: `uvsep`
    "uvsep_no_guard",
    "uvsep_first_guard_only",
    // BUNDLE-M: the inline traversal step (`tnextinl` bit 1)
    "tnext_inl_nonpos_skip",
    "tnext_inl_arr_bound_skip",
    "tnext_inl_array_end_skip",
    "tnext_inl_key_tag_skip",
    "tnext_inl_key_payload_skip",
    "tnext_inl_node_empty_skip",
    "tnext_inl_spill_skip",
    // BUNDLE-L: `cloreuse`
    "cloreuse_guard_skip",
    // BUNDLE-N: inline `math.random` (`randinl`)
    "randinl_empty_skip",
    "randinl_m1_skip",
    "randinl_lim_off",
    "randinl_rot_off",
    "randinl_s3_rot_off",
    "randinl_commit_skip",
    "randinl_float_shift",
    "randinl_retry_skip",
    "randinl_tag_skip",
    "randinl_restore_skip",
    // `libcall` bits 12 to 14
    "tconcat_mt_skip",
    "tconcat_last_skip",
    "tconcat_kind_skip",
    "tconcat_sep_drop",
    "tconcat_sep_first",
    // `libcall` bit 15
    "gsub_max_one",
    "gsub_kind_skip",
    "gsub_unchanged_pat",
    // `libcall` bit 16
    "matchcap_first",
    "matchn_outcome_skip",
    "findn_outcome_skip",
    "tfmt_float_as_int",
    "charn_guard_skip",
    "cleanup_third_dead",
    "cleanup_third_stale",
    // C39: `innerretry`
    "inner_retry_never",
    "inner_retry_unbounded",
    // Section 153E: `nestkeep`
    "nestkeep_roots_only",
    // Section 158L: `leafdepth`
    "leafdepth_any",
    // C38: `sidenest`
    "side_frame_link_never",
    // K3: a side recording that reaches a callee loop head with a root trace before `sidemin` bytecodes goes on through the loop; `fretry` (the retry of a
    // `SideShort` frame attempt is not held to `framemin`)
    "frame_short_aborts",
    "fretry_never",
    "fretry_always",
    // BUNDLE-C: `sbump` (the retry of a side attempt that ended `SideShort` unrolls one level deeper) and `fnpromo` (per-site function roots)
    "sbump_never",
    "fnpromo_never",
    "fnpromo_repeats",
    "fnself_never",
    "fnself_unbounded",
    "fnself_flag_ignored",
    "fnself_recursive_ignored",
    "fnself_mark_skip",
    // BUNDLE-GM: the `gmatch` iterator helper
    "gm_kind_skip",
    "gm_no_commit",
    "gm_end_guard_skip",
    "gm_storm_guard",
    // section 153D.1 (`patsite`): the direct `%x+` step of the `GMATCH` helper scans from the subject start / commits a step the callback refused
    "patsite_src_zero",
    "patsite_refused_commit",
    // section 153D.2 (`strfntls`): the stack-buffer path of `lower` / `upper` / `reverse` drops the last byte
    "strfntls_len_off",
    // C43: the exit storm spared the guard behind the `RANDOM` helper no more
    "rand_storm_guard",
    // BUNDLE-H (`libcall`): n-ary `string.char`, `math.random()`, `string.lower` / `upper` / `reverse` / `rep` on trace
    "charn_range_skip",
    "charn_order",
    "randf_plus_zero",
    "randf_scale_off",
    "lower_is_upper",
    "rep_cap_skip",
    "rep_sep_trailing",
    // BUNDLE-H (`libcall` bits 1 and 2): lean `LIB` entries, inline `type`
    "libk_lean_cmp_swapped",
    "libk_lean_char_args",
    "libk_type_fn_skip",
    "libk_type_index_off",
    "libcall_default_ignored",
    // BUNDLE-R
    "repcls_guard_skip",
    "tunpack_meta_skip",
    "tunpack_len_guard_skip",
    "tunpack_args_guard_skip",
    "tunpack_off_by_one",
    "tonum_fail_guard_skip",
    "libk_lean_find_swapped",
    "tmove_args_guard_skip",
    "tmove_same_guard_skip",
    "tmove_order_flip",
    // BUNDLE-VA: the same-table move reads its elements before the first store
    "tmove_no_preread",
    // BUNDLE-TM: the same-table move emits the guards of every destination element before the first store
    "tmove_interleaved_guards",
    // BUNDLE-N (RETF; N2a)
    "seg_root_code_stale",
    "seg_land_proto_stale",
    "retf_callstatus_unchecked",
    "retf_cframe_unchecked",
    "retf_site_unchecked",
    "retf_k_unchecked",
    "retf_shift_off",
    "retf_no_ci_store",
    "retf_no_reloadk",
    "retf_uvrel_cse",
    "retf_model_uvrel_unshifted",
    "retf_slot_remap_off",
    "retf_results_dest_off",
    "retf_multret_top_unmapped",
    "retf_root_func_stale",
    "retf_ci_stays",
    // BUNDLE-N (N3a)
    "retf_known_unshifted",
    "retf_func_ref_stale",
    "retf_extent_unshifted",
    "retf_maxci_unshifted",
    "retf_model_func_stale",
    "retf_entry_hoist",
    "retf_entry_checks_past",
    "retf_untraced_aborts",
    "retf_second_return_aborts",
    "relink_jumps_to_land",
    "relink_savedpc_off",
    // BUNDLE-H (`tnextinl`)
    "tnext_hdr_never",
    "tnextinl_default_ignored",
    // BUNDLE-J (J2 `hash-D`, lazy PUC hash of short strings; the sites are in rn-core `string.rs` / `heap.rs` / `table.rs`)
    "promote_skip",
    "strtab_idx_raw",
    // docs/JIT_TRACE.md section 157K (`internfast`, the front cache of the string table; the sites are in rn-core `heap.rs`, rn-jit `asm.rs`)
    "sfc_stale_entry",
    "sfc_len_skip",
    "sfc_hit_no_revive",
    "chain_cmp_hash_only",
    "record_mainpos_raw",
    "promote_seed0",
    "strtag_zero",
    "strtag_shift",
    "strtag_wide",
    // BUNDLE-P: P2 `f2ifl` (cheap float-to-int guard behind FFLOOR), P3 byte-load tail of `fast_hash`
    "f2ifl_never",
    "f2ifl_all",
    "bytetail_hi_byte_skip",
    // BUNDLE-P P1 `rearmside` (rearmed entries into young heads whose family has installed side traces)
    "rearmside_never",
    "rearmside_any",
    // C45 `rearmclean` (young rearm entries only into clean families)
    "rearmclean_ignores_faults",
    "rearmclean_ignores_la",
    "rearmclean_default_ignored",
    // BUNDLE-J (J1 `centry`, C-entered function roots)
    "centry_default_ignored",
    "centry_fnmin_kept",
    "centry_weight_ignored",
    "centry_no_head",
    "centry_not_promoted",
    "centry_black_keeps_entering",
    "centry_wait_ignored",
    // BUNDLE-K L1 (`lazyci`)
    "lazy_fill_skip",
    "lazy_leave_root_zero",
    "lazy_fill_top_off",
    "lazy_fill_trap_skip",
    "lazy_fill_cs_off",
    "lazy_fill_newframe_skip",
    "lazy_fill_th_top_skip",
    "lazy_leave_in_handler_skip",
    "lazy_rec_cell_plain",
    "lazy_rec_cell_nozero",
    "lazy_recfail_no_leave",
    "lazy_stub_no_leave",
    "lazy_root_not_set",
    "lazy_ret_root_unchecked",
    "lazy_ret_root_stale",
    "lazy_mat_no_leave",
    "lazy_root_link_root_unset",
    // BUNDLE-L A / B (array loops)
    "aidx_disp_ignored",
    "aidx_off8",
    "aidx_body_reuse",
    "bhoist_no_count_guard",
    "bhoist_no_first_guard",
    "bhoist_no_last_guard",
    "bhoist_last_c_off",
    "bhoist_bound_variant",
    "bhoist_step_any",
    // 5.4 gaps: the control-variable alias of a numeric `for` loop (`opt_loop::ctl_pairs`)
    "ctl_alias_no_guard",
    // BUNDLE-Q (`t1q`): tier-1 `EQ` of objects answered without the interpreter, float `MOD` through `jit_fmod`
    "t1q_eq_same_false",
    "t1q_eq_nomm_true",
    "t1q_eq_second_mm_skip",
    "t1q_mod_sign_skip",
    "t1q_mod_negzero",
    "t1q_mod_inf_fix",
    // BUNDLE-S S2 (`amt`): array reads / stores of tables that have a metatable
    "amt_get_nil_skip",
    "amt_set_nil_skip",
    "amt_set_old_skip",
    // BUNDLE-S S1 (`t1q` bits 2 / 3): Lua `__index` / `__newindex` frames in tier 1
    "s1_self_skip",
    "s1_get_dst_off",
    "s1_savedpc_skip",
    "s1_count_skip",
    "s1_pay_skip",
    "s1_land_skip",
    "s1_obj_orig",
    "s1_close_skip",
    // BUNDLE-T (`coro_fused`): the fused coroutine resume (rn-core `State::resume_fused`)
    "cofuse_room_skip",
    "cofuse_hook_ignored",
    "cofuse_ncalls_skip",
    "cofuse_finish_op_skip",
    "cofuse_wanted_nil_skip",
    "cofuse_results_room_skip",
    "cofuse_prev_c_ignored",
    // N2 (`coro_noyield` / `coro_noresume`): the direct `coroutine.yield` and the inlined fused resume
    "coyield_yieldable_skip",
    "coyield_nargs_wrong",
    "coyield_status_skip",
    "coinl_err_as_ok",
    // N2b (`coro_nodirect` / `coro_nostart`): the direct `coroutine.wrap` function / `coroutine.resume`, the fused start
    "codirect_hook_ignored",
    "codirect_true_skip",
    "codirect_nil_pad_skip",
    "codirect_rest_flag",
    "costart_func_off",
    // BUNDLE-V: V1 (`t1q` bits 4 / 5: arithmetic metamethod frames, tail calls and general returns in metamethod frames), V2 (`upbar`)
    "bv_tail_nil",
    "bv_ret_first_nil",
    "upbar_skip",
    "upbar_asm_skip",
    // BUNDLE-Q: in-place last PHI update
    "phi_inplace_nocopy",
    // F4 (`snapprune`): bytecode-liveness pruning of the dead numeric temporaries of snapshots
    "prune_live_temp",
    "prune_local",
    "prune_collectable",
    // (`prune_loop_carried`: liveness without the back-edges and without the protection of the locals, so a value that the next iteration reads looks dead)
    "prune_loop_carried",
    "prune_after_call",
    // F5 (`hstoreguard`): the `__newindex` guard that replaces the old-value check of `HSTORE`
    "hstore_nomt_check_skipped",
    "hstore_mt_stale",
    "hstore_known_nonnil_wrong",
    // G1 (`guarddiet`): transitive entry state of a side trace's chain, room checks of a guard-free link entry
    "entry2_transitive_stale",
    "entry_inherit_wrong_slot",
    "room_skip_bigger_frame",
    // H1 (`hkaddr`): the `HREFK` address folded into the access
    "hrefk_fold_wrong_disp",
    // S4 (layout id of hash parts with >= 8 nodes): the clears at every key-change site (rn-core `table.rs`) and the inline NEWREF's
    "shape_stamp_not_bumped_on_newkey",
    "shape_collide_move_no_clear",
    "shape_gc_deadkey_reuse",
    "shape_weak_clear_skip",
    "shape_nr_id_skip",
    // S4 (`shapeguard`): the shape guard (`HSHAPE`) of the recorder, the interning of ids and the exit policy
    "shape_guard_skipped",
    "shape_stale_across_rehash",
    "shape_header_fact_kept_over_alloc",
    "shape_demote_never",
    "shape_id_reuse",
    "shape_miss_counts_hot",
    "shape_fallback_key_skip",
    "shape_nofill_ignored",
    "shape_drop_keeps_cover",
    // R1 (`regcarry`): register-carrying transitions (docs/JIT_TRACE.md section 16)
    "carry_plain_no_store",
    "carry_drop_move",
    "carry_in_drop_move",
    "carry_store_dropped",
    "carry_exit_tag_skip",
    "carry_no_stale_flag",
    "carry_dense_skip",
    "carry_sig_ignored",
    "carry_wb_prune_live",
    "carry_demote_copied",
    "carry_entry_snap_bare",
    // R1 / K5: the hoisted entry checks of a side trace with carried loads: placed in front of the `BUDGET` charge (refund `n` for no charge) with an entry snapshot that does not name the carried slots
    "entry_checks_before_budget",
    // H7 (recursion protocol diet)
    "addframe_push_off",
    "stack_cmp_strict",
    "ci_next_wrong_word",
    // K1: mixed integer / float `math.min` / `math.max` (the recorded compare decides the branch and the result type), `table.remove(t, pos)`
    "k1_mix_take_a",
    "k1_mix_le",
    "k1_trm_len_guard_skip",
    "k1_trm_pos_guard_skip",
    "k1_trm_shift_off",
    "k1_trm_last_keep",
    // K2: method recursion marks the prototype `selfref` (the extended `FnShort` budget of its entry head)
    "fnrec_mark_skip",
    "fnrec_proto_ignored",
    // K5 (`slotlive`): a store over a slot that the trace already proved non-nil takes no `__newindex` / old-value guard
    "slotlive_nil_between",
    "slotlive_index_off",
    "slotlive_hload_stale",
    // L1 (`bytext`): the inline `string.byte` reads long strings with external bytes through their pointer
    "bytext_inline_read",
    // L2: the first two keys of a fresh object table without the general rehash chain (rn-core `insert_small`)
    "smallins_order_swap",
    // 215BX (`grow_fast`): the closed-form growth step of an append (rn-core `grow_append`, the one-node shortcut of `rehash_append`)
    "growfast_key_any",
    "growfast_dense_skip",
    "growfast_size_plus1",
    "growfast_hashint_any",
    "growfast_nil_skip",
    // K7 (an AREF is never a PHI)
    "aref_phi_cse",
    // S1 (`lazystub`): deferred exit stubs (docs/JIT_TRACE.md section 31)
    "lazystub_reloadk",
    "lazystub_resume_v8",
    "lazystub_resume_xmm",
    "lazystub_dbl_skip",
    "lazystub_site_rel_pos",
    // P1 (`presize`): constant-key insertion groups into a fresh table presized to the interpreter's final layout (docs/JIT_TRACE.md section 32)
    "p1_image_check_skip",
    "p1_window_any",
    "p1_memo_any",
    "p1_memo_dunder",
    "presize_no_free",
    // E1 (`recunroll`): up-recursion unrolling (docs/JIT_TRACE.md section 34)
    "h9_inl_push_skip",
    "h9_inl_savedpc_off",
    "h9_inl_bump_off",
    "h9_maxci_short",
    "h9_fallback_never",
    "h9_fail_penalised",
    "h9_demote_ignored",
    "h9_code_rule_never",
    "h9_doom_never",
    "h9_shape_any",
    // E2 (`idfold`): region-scoped callee identity (docs/JIT_TRACE.md section 34)
    "idfold_outer_unchecked",
    "idfold_rootret_inner",
    "idfold_ustore_family",
    "idfold_push_proto",
    // E4 (`lazyloop`): lazy frames for recursion families with loops (docs/JIT_TRACE.md section 35)
    "lazyloop_retf_ok",
    "lazyloop_decide_any",
    "lazyloop_root_not_set",
    // E5 (`midfold`): region-scoped method identity (docs/JIT_TRACE.md section 35)
    "midfold_outer_unchecked",
    "midfold_rootret_inner",
    "midfold_store_family",
    "midfold_recv_any",
    "midfold_push_proto",
    "midfold_reg0_any",
    "midfold_check_true",
    "midfold_first_keep",
    // docs/JIT_TRACE.md section 36.1: the entry failure of a side trace inside a lazy region
    "lazy_sidefail_no_leave",
    // E6 (`dlink`): direct exit-to-side links, the budget register across native transfers (docs/JIT_TRACE.md section 36)
    "dlink_refund_off",
    "dlink_store_skip",
    "dlink_unlink_skip",
    "dlink_vb_fb_nostore",
    // T4 (`t4`): the guards of a native return at the end of the trace (docs/JIT_TRACE.md section 46)
    "t4_late_start_snap",
    // T5 (`t5`): object keys on trace (docs/JIT_TRACE.md section 48)
    "hrefo_lsize_skip",
    "hrefo_hash_64",
    "hrefo_nil_meta_skip",
    "hrefo_abs_meta_skip",
    "hrefo_abs_lsize_skip",
    "tset_key_tag_int",
    // T7 (`t7`): leaf-function roots (docs/JIT_TRACE.md section 48)
    "t7_fnmin_kept",
    "t7_leaf_any",
    // T9 (`innerlink`): nested-loop trace linking (docs/JIT_TRACE.md section 47)
    "innerlink_prep_never",
    "innerret_never",
    "innerret_no_wake",
    // 186AU (`innerlink` bit 6): the prep link only into the loop of a recursive prototype
    "innerlink_rec_ignored",
    // E9 (`t1call`): the tier-1 call protocol (docs/JIT_TRACE.md section 37)
    "t1_jret_site_next",
    "t1_jret_ignore_mark",
    "t1_jret_no_setk",
    // docs/JIT_TRACE.md section 38 (`deepprobe`): a deep site picks the longest of its probe iterations
    "deepprobe_never",
    "deepprobe_any_try",
    "deepprobe_uniform_keep",
    "deepprobe_abort_keeps",
    // docs/JIT_TRACE.md section 39.1 (T1, `retfsel`): RETF for function-entry families where the caller's loop is traced and no recursion is popped
    "retfsel_never",
    "retfsel_untraced_ok",
    "retfsel_recursion_ok",
    "retfsel_outer_loop",
    // docs/JIT_TRACE.md section 44.1 (T6, `ctor`): the fused constructor of tier 1
    "ctor_nil_value",
    "ctor_flags_skip",
    "ctor_layout_skip",
    "ctor_mainpos_off",
    "ctor_collide",
    "ctor_any_reg",
    // docs/JIT_TRACE.md section 44.1 (T6 bit 1): mixed integer / float `math.min` / `math.max` of tier 1
    "t6_mm_big_skip",
    "t6_mm_conv_skip",
    // docs/JIT_TRACE.md section 44.2 (T8, `libcall` bit 10): `string.find` with a pattern on trace (`LIB FINDP`)
    "findp_init_skip",
    "findp_caps_skip",
    "findp_end_off",
    "findp_outcome_skip",
    // docs/JIT_TRACE.md section 44.2 (T8, `libcall` bit 11): `string.match` on trace (`LIB FINDM` + `SUB`)
    "findm_span_off",
    "findm_caps_skip",
    "findm_outcome_skip",
    // docs/JIT_TRACE.md section 44.3 (`blfirst`): blacklist at the first unchangeable abort
    "blfirst_never",
    "blfirst_side_always",
    // docs/JIT_TRACE.md section 43.1 (TR24c, `restarts`): in-place `Unstable` restarts of a root recording
    "restarts_never",
    "restarts_unbounded",
    // docs/JIT_TRACE.md section 39.2 (T3, `heatside`): side traces beyond `maxside` for exits that keep coming back, within a state budget
    "heatside_never",
    "heatside_cap_ignored",
    "heatside_budget_ignored",
    "heatwait_ignored",
    "heatdepth_ignored",
    "heatdefer_counts_la",
    // docs/JIT_TRACE.md section 41 (N1, the loop-body diet): `ixfuse` (constant index offset in the access displacement)
    "ixfuse_tag_disp0",
    "ixfuse_tag_disp_neg",
    "ixfuse_pay_disp_pos",
    // N1c (`cloop`): the counted-loop back-edge
    "cloop_cnt_imm2",
    "cloop_no_fixup_cnt",
    // docs/JIT_TRACE.md section 59 (`budhoist` / `pollk`): the hoisted loop budget
    "bh_chunk_end_bias_long",
    "bh_refund_skip",
    "bh_bias_skip",
    // docs/JIT_TRACE.md section 63 (`bhmin`): the per-loop policy of the hoisted budget
    "bhmin_ignored",
    // N1b (`nidx`): the carried negated index
    "nidx_disp_off1",
    "nidx_step_sign",
    "nidx_entry_off1",
    // N1d (`leaadd`)
    "leaadd_disp_off1",
    // docs/JIT_TRACE.md section 154G (`ivreduce`): the loop variable restored as `0 - ne`
    "ivr_stub_no_neg",
    "ivr_rust_no_neg",
    "ivr_flag_dropped",
    "ivr_cold_c0",
    "ivr_cold_no_neg",
    "ivr_keep_always",
    "ivr2_single_ok",
    "aidx2_pre_cse",
    // docs/JIT_TRACE.md section 49 (C1, `cspeed`): the compile-speed levers emit the code of the old paths (`ccheck`)
    "cspeed_ra_unfuse_skip",
    "cspeed_sink_cand_miss",
    // docs/JIT_TRACE.md section 50 (`slink`): register-passing side links (the carry link entry)
    "slink_store_skip",
    "slink_tag_skip",
    "slink_refund_off",
    "slink_count_skip",
    // docs/JIT_TRACE.md section 51 (`rapol`): policy levers of the trace register allocator
    "callspill_no_reload",
    // docs/JIT_TRACE.md section 52 (`sinkmm`, `resink`): the sunk-frame stub for metamethod frames, sunk allocations replayed into side traces
    "sinkmm_unatt_inline",
    "resink_copy_skip",
    "resink_flag_ignored",
    "resink_rcell_skip",
    "resink_revert_slot_off",
    "resink_setmt_guard_any",
    "resink_handler_mat",
    // docs/JIT_TRACE.md section 53 (`cspeed` lever `FWDSNAP`): the side-trace forwarding pass's snapshot copy (`ccheck`)
    "fwdsnap_frame_stale",
    // docs/JIT_TRACE.md section 54 (R2, `t1g`): the tier-1 generic-`for` paths (`CLOSE` skip, lean `next`)
    "t1g_close_tbc_skip",
    "t1g_close_level_skip",
    "t1g_next_fn_skip",
    // docs/JIT_TRACE.md section 59 (`reroot`): a root on the minority direction of its loop is re-recorded once with a path constraint
    "reroot_never",
    // docs/JIT_TRACE.md section 62 (`rerootchk`): the probation check of a `reroot` re-record
    "rerootchk_keep_always",
    "rerootchk_revert_always",
    // docs/JIT_TRACE.md section 68 (`regcall`): `LIB` calls with register arguments (`Op::CallD`, the register entries)
    "regcall_args_rot",
    "regcall_arg2_skip",
    // docs/JIT_TRACE.md section 64 (`wgcall`): the call weight of the start gate's loop length is ignored
    "wgcall_weight_skip",
    // docs/JIT_TRACE.md section 78.1 (`stitch`): continuation traces and stitching for non-recursive code
    "stitch_cont_refused",
    "stitch_side_never",
    "stitch_tprep_never",
    "gm_end_probe_skip",
    "gmnew_swapped",
    "fmt0_guard_skip",
    "concat_empty_guard_skip",
    // docs/JIT_TRACE.md section 78.2 (`fnleaf`): short dynamic-leaf function roots
    "fnleaf_never",
    // docs/JIT_TRACE.md sections 78.3 (`wgloop`), 78.4 (`outerlink`)
    "wgloop_never",
    "outerlink_never",
    // docs/JIT_TRACE.md section 78.7 (`stitch` bit 6): continuation roots only behind stitching exits
    "stitch_fed_ignored",
    // docs/JIT_TRACE.md section 76.2 (`sideback`): a failed side recording sets no back-off wait
    "sideback_no_wait",
    // docs/JIT_TRACE.md section 76.3 (`sideblf`): the first failure never blacklists the exit
    "sideblf_never",
    // docs/JIT_TRACE.md section 76.4 (`carena`, rn-core `carena::set_mut_carena` bit 1): a chunk is recycled while one of its blocks is live
    "carena_recycle_live",
    // section 76.4 (`carena`, bit 2): `realloc` grows any block of the current chunk in place, not only the newest
    "carena_grow_any",
    // section 76.9 (`cspeed` lever `FIXSUM`): the prefix sums of the step costs are shifted by one step
    "fixsum_shift",
    // section 76.9 (`cspeed` lever `PRUNEQ`): every snapshot is copied whole (nothing pruned)
    "pruneq_copy_all",
    // section 76.10 (`t1exit`): the shared tier-1 exit sequence names the next instruction
    "t1exit_pc_off",
    // section 76.11 (`hdrcse`): the recorder's header-load reuse ignores the header barriers (allocation, insertion, calls)
    "hdrcse_no_barrier",
    // section 76.10 (`t1exit` bit 1): the helper trampoline exchanges the thread and `ci` arguments
    "htramp_swap_args",
    // section 76.10 (`t1exit` bit 2): the rolled `__index` chain answers nil when it runs out of levels
    "chain_end_nil",
    // section 83.1 (`lzinner`): the inner entry of a loop trace of a lazy-aware family stores the region root (as an outer entry does)
    "lzinner_root_store",
    // section 89.1 (`lzretf`): the region root pops like a lazy frame (no exit at the `LROOT` test)
    "lzretf_root_pops",
    // section 89.1 (`lzretf` bit 2): the native return at another site refunds one instruction too many
    "lzretf_alt_refund_off",
    // section 98.1 (`lzretf` bit 2): the native return at another site takes the refund of the first snapshot behind the pop (its steps up
    // to that snapshot and the recorded site's landing label are not refunded)
    "lzretf_alt_snap_refund",
    // section 98.4: tier 1's slow-path error exit keeps the pre-paid rest of the block (an error raised by a table helper mid-block)
    "t1_err_refund_skip",
    // section 93.1 (`peep` bit 1): the `TBAR` test form does not test the value's colour
    "peep_tbar_white_skip",
    // section 93.2 (`smallkeys`): the last node of a small node vector is not checked
    "smallkeys_last_skip",
    // section 80.1 (`gexit`): the state's shared exit routine is built without the resume path of the deferred stubs
    "gexit_no_resume",
    // section 80.1 (`gexit` bit 1): the trampoline stores a constant exit number instead of the compact stub's
    "gexit_exitno_imm",
    // section 85.1 (`cspeed` lever `SINKD`): the snapshot rebuild reuses the last field group of a sunk table whatever its store prefix
    "sinkd_group_any",
    // section 85.2 (`cspeed` lever `FWDK`): the constant table of the loop / forwarding copy memoises a copy under the next constant too
    "fwdk_key_shift",
    // section 87 (`asmfuse`): the fused pass evicts a value without its reload behind the evicting instruction
    "asmfuse_no_reload",
    // section 87 (`asmfuse`): the fused pass gives a spilled value its slot but no store at its definition
    "asmfuse_no_store",
    // section 87 (`asmfuse`): the second operand of a two-address op may get the destination's register
    "asmfuse_two_addr",
    // section 87 (`asmfuse`): the call site of a helper call saves no general register
    "asmfuse_call_live",
    // section 91 (`fusecov`): an evicted pinned value's open exit maps keep its register
    "fusecov_patch_skip",
    // section 91 (`fusecov` bit 1): the native return's guards are left out of a fused body
    "fusecov_rrg_skip",
    // section 103.1 (`fusecov` bit 3): the fused pass's home slots are left out of its allocation (exits read spill slots never stored)
    "fusecov_home_lost",
    // section 103.3 (`tfck`): the iterator-frame exits of a generic-`for` family wait `hot_exit` only
    "tfck_ignored",
    // section 107 (`headadapt`): the selector displacement is off by one byte
    "headadapt_rel_off",
    // section 107: the alternative wins without the margin
    "headadapt_no_margin",
    // section 107: the slowest variant is kept
    "headadapt_slowest",
    // section 107: the cost estimate leaves the gap of a cut out
    "headadapt_cost_ignored",
    // section 107: a cut stay waits for the tick instead of entering again at once
    "headadapt_no_reenter",
    // section 107: the warming stay of a variant counts as a sample
    "headadapt_warm_ignored",
    // docs/JIT_TRACE.md section 81.2 (`eflazy`): the head's set of slots whose entry checks failed is ignored by `entry_checks`
    "eflazy_ignored",
    // docs/JIT_TRACE.md section 84.2 (`mrset`): the values of an open-list `SETLIST` are stored in reverse order
    "mrset_vals_reversed",
    // section 97.1: the `+verify` segment oracle's store comes before the parent exit map's stores in a `dlink` entry (it clobbers a parent spill slot)
    "dlink_oracle_first",
    // 187AV (`dj`): the proven link of a side trace patched into a direct jump to the root's second entry (docs/JIT_TRACE.md section 187AV)
    "dj_sig_ignored",
    "dj_room_ignored",
    "dj_unpatch_skip",
    "dj_site_stale",
    "dj_rec_stale",
    "dj_flush_restore_skip",
    // 201BJ (`nfroot`): the second inner entry of native-frame roots and the proof of the frame a native push creates (docs/JIT_TRACE.md section 201BJ)
    "nfroot_proof_ignored",
    "nfroot_offer_stale",
    "nfroot_facts_all_int",
    "nfroot_facts_off_by_one",
    "nfroot_i2_room_skip",
    "nfroot_i2_load_skip",
    // section 86.1 (TAILF, `retf` bit 10): the moved arguments land one slot above the callee's parameters
    "tailf_args_unshifted",
    // section 86.1: the segment after a `TAILF` keeps the replaced caller's prototype (exits land in the caller's code)
    "tailf_seg_proto_stale",
    // section 86.1: the root's closure ref stays the replaced caller's (the callee's upvalue loads read the caller's closure)
    "tailf_func_ref_stale",
    // section 86.1: the native frame replacement does not store the callee into the function slot
    "tailf_func_store_skip",
    // section 86.1: the native frame replacement keeps the caller's `ci.kcache`
    "tailf_kcache_skip",
    // section 86.1: the native frame replacement does not set `CIST_TAIL`
    "tailf_cist_tail_skip",
    // section 101.1 (`tailf0`): no TAILF before a pop (the knob is inert)
    "tailf0_never",
    // section 101.1: an exit decides "segment 0" by the pop count (a TAILF segment before any pop lands with the entry prototype's code)
    "tailf0_code_by_pops",
    // section 101.1: no root native tail call with its pop
    "tailnat0_never",
    // section 102.2 (`gmtid`): the identity guard of the identity-first `getmetatable` is not emitted (another metatable passes the compare)
    "gmtid_guard_skip",
    // section 102.2: the identity-first form is never taken (the knob is inert)
    "gmtid_never",
    // section 104.1 (`abpred`): no side abort is remembered (every retry is recorded)
    "abpred_never",
    // section 104.1 (`abpred` bit 3): identical leaf samples count once
    "abpred_fnsig_ignored",
    // section 104.2 (`tickjit`): the knob does not reach the sampling tick
    "tickjit_ignored",
    // section 102.3 (`cloop` bit 1): a back-edge move into a register the loop-ending guard's snapshot reads is hoisted anyway
    "cloopmv_snap_ignored",
    // section 108.1 (`numwiden`): the kind of a dynamic number is not guarded where a reader needs its subtype
    "numw_res_kind_skip",
    // section 108.1 (`numwiden`): a widened load accepts any tag (not only integers and floats)
    "numw_load_tag_any",
    // section 108.1 (`numwiden`): a widened load converts an integer of any magnitude
    "numw_load_range_skip",
    // section 108.1 (`numwiden`): an exit restores every dynamic number as a float
    "numw_restore_float",
    // section 108.1 (`numwiden`): the snapshots carry no kind entries behind dynamic numbers
    "numw_snap_kind_skip",
    // section 108.1 (`numwiden`): a sunk table's dynamic-number field has no kind entry
    "numw_sink_kind_skip",
    // section 108.1 (`numwiden`): the normalisation of an integer -0.0 is skipped
    "numw_negzero_kept",
    // section 108.1 (`numwiden`): a dynamic number that may be an integer -0.0 is used in a float operation unnormalised
    "numw_nz_kept",
    // section 108.1 (`numwiden`): bit 1 never marks a site (the knob is inert)
    "numw_site_never",
    // section 108.1: an integer beyond 2^53 meets a dynamic number in floats (range-guarded, the guard fails at once)
    "numw_big_int_mixed",
    // section 110.2 (`strtoinl`): the inline `tonumber` accepts a string of more than nine digits (the value of the first nine)
    "strtoinl_long_ok",
    // section 110.2 (`strtoinl`): the inline `tonumber` takes the bytes `:` .. `?` for digits
    "strtoinl_digit_any",
    // section 110.3 (`purebx`): the unchecked byte load of a `string.byte` range reads the byte behind the position
    "purebx_off_by_one",
    // section 110.4 (`cloop` bit 3): a loop with a back-edge move into a spill slot never takes the counted tail (the bit is inert)
    "cloopsp_never",
    // section 105.1 (`loopdebt`): a fired loop debt compiles nothing
    "loopdebt_ignored",
    // section 105.2 (`dynpol` bits 5 / 7): the nested-loop rules refuse nothing
    "dynpol_nested_ignored",
    // section 105.4 (`t1cowrap`): the tier-1 wrap call path asks for one result too many
    "t1cowrap_nres_off",
    // section 118 (`coent` bit 6): the tier-1 yield row keeps one yielded value too many
    "coyield_t1_nvals_off",
    // section 118 (`coent` bits 4 / 7): the direct switch of `coroutine.resume` puts the first value where `true` belongs
    "cowsw_true_skip",
    // section 118: the direct switch does not pad the wanted results beyond the yielded values with nil
    "cowsw_nil_pad_skip",
    // section 118: the direct switch does not count the resume as a C call (the C-stack limit moves)
    "cowsw_ncalls_skip",
    // section 111A.3 (`sinkdead`): no sunk table is left unbuilt (the knob is inert)
    "sinkdead_never",
    // section 111A.3 (`sinkdead`): one dead slot is enough to leave a sunk table unbuilt (a live slot that names it gets `nil`)
    "sinkdead_any_slot",
    // section 111A.3 (`sinkdead`): the liveness of a suspended caller is taken at its first instruction instead of behind its `CALL`
    "sinkdead_caller_pc",
    // section 111A.4 (`hdrbar`): the forward / loop pass gives a trace with a barrier op up as before (the knob is inert)
    "hdrbar_never",
    // section 111A.4 (`hdrbar`): a barrier that can touch any table forgets nothing (header loads, bounds facts, the memory log survive it)
    "hdrbar_no_cut",
    // section 111A.4 (`hdrbar`): the header loads of a table the trace allocated survive an insertion into it
    "hdrbar_tab_no_cut",
    // section 111A.4 (`hdrbar`): every table counts as allocated by the trace and not passed on (an insertion cuts the loads of its own ref only)
    "hdrbar_fresh_any",
    // section 111A.4 (`hdrbar`): a constructor's field store is the same cell as a load of that key from any table
    "hdrbar_newref_any_table",
    // section 111A.4 (`hdrbar=1`): the traces that are not peeled pass their barriers too (level 1 behaves as level 2)
    "hdrbar_rolled_any",
    // section 111A.5 (`sinkphi`): no loop-carried table is sunk (the knob is inert)
    "sinkphi_never",
    // section 111A.5 (`sinkphi`): the table of the previous iteration is described by the pre-roll's field values (not the `PHI`s)
    "sinkphi_stale_field",
    // section 111A-T (T1, rn-core co-allocated tables): a dead co-allocated table gives back only its header's bytes
    "coalloc_free_hdr",
    // section 111A-T (T1): the node bytes of an inline hash part stay accounted when the part moves out at a rehash
    "coalloc_moveout_count",
    // section 111A-T (T1): the `lastfree` pointer of an inline 8-node part starts one node early
    "coalloc_lastfree_off",
    // section 111A-T (`mattpl`, rn-core `new_table_tpl`): a table rebuilt from its template gets the values in reverse key order
    "mattpl_val_order",
    // section 111A-T (`mattpl`): no sunk table is rebuilt from a template (the knob is inert)
    "mattpl_never",
    // section 111A-T (`tnewfast` bit 0): the lean `TNEW` entry passes the hash and array operands the wrong way round
    "tnewlean_sizes_swapped",
    // section 111A-T (`tnewfast` bit 1): no `TNEW` is allocated inline (the bit is inert)
    "tnewinl_never",
    // section 111A-T (`tnewfast` bit 1): the inline allocation does not look at the collector's threshold
    "tnewinl_no_gc_check",
    // section 111A-T (`tnewfast` bit 1): the inline allocation does not account its bytes
    "tnewinl_count_skip",
    // section 111A-T (`tnewfast` bit 1): the inline allocation leaves the last node as the block held it
    "tnewinl_node_stale",
    // section 111A-T (`tnewfast` bit 1): the inline `{}` stores a null node pointer instead of the dummy node
    "tnewinl_empty_node",
    // 182AQ (`tnewfast` bit 2): the inline array table does not store its length hint
    "tnewinl_arr_hint_skip",
    // 182AQ (`tnewfast` bit 2): the inline array table of 1 or 2 slots puts the array pointer at the end of `c` slots (no spare capacity)
    "tnewinl_arr_cap_exact",
    // ---- section 111A-L (one block: `farr`, `streqx`, `bhcall`, `caseid`) ----
    // `farr`: a NaN loaded from a float array is taken for a float (an empty slot reads as a number)
    "farr_nan_skip",
    // `farr`: the float-array guard of a table tests nothing
    "farr_chk_skip",
    // `farr`: a recorded store of a non-float does not clear the float-array bit of its table
    "farr_clear_skip",
    // `farr`: a float-array guard holds for the rest of the recording (also behind helpers that store into arrays)
    "farr_chk_stale",
    // `farr`: the body copy of a float-array guard of a loop-invariant table is dropped although the loop clears the bit of some table
    "farr_chk_hoist_any",
    // `farr`: a nil stored into an array by a trace keeps the slot's old payload (not a NaN)
    "farr_nil_payload_skip",
    // `farr` (rn-core): new array slots of a float array keep their stale payloads
    "farr_fill_skip",
    // `farr` (rn-core): `arr_set` of a non-float keeps the float-array bit
    "farr_core_clear_skip",
    // `streqx`: the fused form is never taken (the knob is inert)
    "streqx_never",
    // `streqx`: the same string object counts as unequal
    "streqx_ptr_eq_ne",
    // `streqx`: two long strings of different lengths count as equal
    "streqx_len_diff_eq",
    // `streqx`: two long strings whose last eight bytes differ count as equal
    "streqx_tail_ne_eq",
    // `bhcall`: a barrier or string-compare call site keeps the budget in the loop (the knob is inert)
    "bhcall_never",
    // `prunenil`: no dead collectable temporary is restored as nil (the knob is inert)
    "prunenil_never",
    // `caseid`: `string.lower` / `string.upper` of any short string return the argument
    "caseid_any",
    // section 111B.6 (`recx` bit 0): no long return is taken as the plain form
    "recx_retk_never",
    // ... the generic `for` ranges are not excluded (a pending closing value is skipped)
    "recx_retk_in_for",
    // (`recx` bit 1): no root tail call ends with the stitching exit
    "recx_tstitch_never",
    // (`recx` bit 2): no tail-called body is recorded in place
    "recx_tinl_never",
    // (`recx` bit 3): no `RETURN0` is the native return of `nil`
    "recx_nilfill_never",
    // (`recx` bit 4): no root is recorded for one `top`
    "recx_etop_never",
    // ... the entry does not compare `thread.top`
    "recx_etop_unchecked",
    // ... the entry snapshot (a failed entry guard) has no `top` (section 117)
    "recx_etop_entry_snap_bare",
    // (`recx` bit 5): the foreign return does not compare the wanted count
    "recx_foreign_cs_any",
    // ... the caller is resumed with the callee's constants register
    "recx_foreign_k_stale",
    // section 111B.7 (`topstub`): no exit with a `top` gets an inline stub
    "topstub_never",
    // ... the stub stores a `top` one slot too high
    "topstub_off_by_one",
    // section 111B-R (`cspeed` lever `RMODEL`): the recorder keeps no model contents although the lockstep runs
    "recd_model_light_always",
    // section 111B-R (`cspeed` lever `RPOOL`): the table registry of a recording is handed to the next one with its entries
    "recd_pool_dirty",
    // section 111B-R (`cspeed` lever `RSTEP`): the slot map of the step start is the current one (the journal is not undone)
    "recd_journal_no_undo",
    // section 111B-R (`cspeed` lever `RFOLD`): the quick fold check takes `SUB` for an op without a rule
    "recd_foldq_sub_norule",
    // section 111B-R (`tlpred`): no side recording is predicted `TooLong`
    "recd_tlpred_never",
    // section 111B-R (`cspeed` lever `T1LOW`): the in-place peephole keeps a jump to the label that follows it
    "t1c_peephole_keep_jmp",
    // section 111B-R (`cspeed` lever `T1LOW`): the typed registers of a landing label lose the last one
    "t1c_types_drop_last",
    // section 111B-P (`lazyexit`): an exit description built at its first exit reads the locations of the snapshot before it
    "lzexit_stale_loc",
    // section 111B-P (`lazyexit`): the light scan of a snapshot reports no register (the stub decision takes every scratch register for free)
    "lzexit_gprs_none",
    // section 111B-P (`denc`): the one-op stub of a deferred exit carries no deferred tag (its stub is never assembled)
    "denc_defer_tag_lost",
    // section 111B.8 (`budhoist` bit 1): no body with barrier calls gets the hoisted budget
    "bhtbar_never",
    // section 116.4 (`farr`): a table becomes a float array at an array growth without its values being looked at
    "farr_grant_noscan",
    // section 116.4 (`farrdup`): a clear is taken as covered by an earlier one across a helper call
    "farrdup_across_call",
    // section 116.4 (`farrdup`): a checked load of a float or nil also proves the table is no float array
    "farrdup_load_any",
    // section 112 (`cspeed` lever `LOOP2`): the body copy of a snapshot map takes a slot from the loop state although the recorded map names it
    "loop2_seen_stale",
    // section 112 (`LOOP2`): a copied snapshot is memoised under the next source snapshot
    "loop2_memo_shift",
    // section 112 (`BE2`): a snapshot entry of a slot with several loads leaves the other loads their stack homes
    "be2_home_multi_keep",
    // section 112 (`cspeed` lever `ENC2`): a label reference of the encoder names the next label of the program
    "enc2_label_shift",
    // section 112 (`cspeed` lever `SINK2`): the analysis of a sinking candidate does not visit the last user of the table
    "sink2_last_user_miss",
    // section 112 (`cspeed` lever `FWD2`): a lookup of the memory log passes over the hash accesses of the same key too
    "fwd2_same_key_skip",
    // section 113C (forwarding while recording): a key insertion into a table allocated on the trace forgets nothing about that table
    "rfwd_kill_skip",
    // section 113C: an op that may change a table header or run code is no barrier for the recorder's memory log
    "rfwd_no_barrier",
    // section 113C (the indexed memory log): a store to the same key of another table does not stand between an access and a later load
    "midx_group_store_ignored",
    // section 113C: a step whose first guard was replaced by forwarding takes its snapshot from the slot map as it is at the next guard
    "rfwd_elided_snap_late",
    // section 113C: a table allocated on the trace never counts as stored somewhere (a ref loaded later is never that table)
    "rfwd_escape_never",
    // section 113C: a trace whose shape hash is read keeps the recorder's constants (with the ones nothing names)
    "rfwd_consts_as_recorded",
    // section 113C (`cspeed` lever `LOOP3`): a guard the loop pass emits keeps the placeholder snapshot it was looked up with
    "loop3_snap_unset",
    // section 114C: the recorder's memo of the header guards of a hash access ignores the forwarding epoch (a barrier or a key insertion since)
    "recmemo_epoch_ignored",
    // section 114C: an entry of the memo of `TraceIr::konst` is trusted without looking at the constant it names
    "kmemo_unverified",
    // section 114C: the recorder's step table loses the count of a step
    "stepinfo_cost_zero",
    // section 115C: the pipeline's resolver reads the tier-1 label cell of the next pc (an exit continues one instruction late)
    "res115_pc_next",
    // section 113D (`be2`): the direct encoder drops a byte store
    "be2_enc_drop_store",
    // section 113D (`be2` bit 1): the linker of a directly encoded trace does not rebase the references of a forward piece
    "be2_link_fix_base",
    // section 113D (`be2`): the direct encoder writes a displacement that fits a byte in four (same instruction, other bytes)
    "be2_enc_disp32",
    // section 114D (stage W): the first guard of a snapshot is taken to be its last
    "facts_snap_first_late",
    // section 114D (stage A): the lazy exit source reads each snapshot's locations from where the previous map starts
    "snaplocs_start_prev",
    // section 114D (stage X, `xdefer`): every snapshot is vouched for without the entry check
    "xdefer_check_skip",
    // section 115D (stage 5): a snapshot with several guards pins nothing in the fused pass's exit-map loop
    "fa_exitmap_no_pin",
    // section 115D (stage 2): the direct encoder's writer gives an ALU immediate that fits a byte four bytes
    "benc_imm8_wide",
    // section 200BI (`fastemit`): the lean emitters leave an `EQ` / `NE` guard on the relation itself, read a table field one byte off,
    // compare the tag of an `SLOAD` guard one off
    "fastemit_cmp_cc",
    "fastemit_fload_off",
    "fastemit_sload_tag",
    // (`EQREF` leaves when the identity holds; `FCMP` `<` is compiled as `<=`)
    "fastemit_eqref_cc",
    "fastemit_fcmp_cc",
    // (the `HREFK` + `HLOAD` pair reads the value from the tag word / drops the type check of the load)
    "fastemit_hk_val",
    "fastemit_hk_tag",
    // section 209BR (`fastemit` bit 64, `TNEW`): the block is popped off the next size class's list / the limit failures leave through the label
    // that does not restore the saved register / the header word's node exponent is one too large / the lowest live register is not saved around the
    // helper call
    "fastemit_tnew_class",
    "fastemit_tnew_label",
    "fastemit_tnew_hdr",
    "fastemit_tnew_save",
    // section 212BU (`fastemit` bit 128, `TNEW` in the generic walk): the lean emitter is given a call site without live registers
    "fastemit_tnew_old_live",
    // section 115D (stage 4): the fused pass vouches for every exit map it writes
    "xvouch_all",
    // section 120A (S3): sinkdead's liveness reuses the previous snapshot's caller frames whatever its frame links
    "sinklive_memo_any",
    // section 120A (S2, `uvge`): the one-instruction range guard of an upvalue access compares with 0 and never exits
    "uvge_never_exits",
    // section 122B.1 (`gcdefer` bit 2): a poll exit never resumes its trace behind the poll (the deferred step is taken, then the old exit)
    "pollgc_never",
    // section 122B.1 (`gcdefer` bit 4, `uvkroot`): a trace's identity closures are not made roots (a collection may free them and flush it)
    "uvkroot_skip",
    // section 122B.1: a shape guard's zero-id exit never resumes its trace (the old exit to tier 1 after the fill)
    "shaperes_never",
    // section 124B.1: a lazy-aware side trace of a parent that is not lazy-aware does not store the region root at its entry
    "lazy_side_region_unset",
    // section 124B.3 (`hdrbar` bit 3): every peel across barriers is kept, however little its body reuses
    "hdrbar_worth_any",
    // section 127B.1 (`pfam` bit 6): a function-entry family keys the closure's prototype alone, not its upvalue closures (every pipeline one member)
    "fnfam_key_shallow",
    // section 127B.1: a function-entry family is switched on for any closure, also one without upvalue closures
    "fnfam_any_fn",
    // section 127B.1: the family dispatch cache keeps one entry (the second entry is never filled)
    "fam_cache_one",
    // section 127B.1: a function-entry family is switched on also for a recursive closure (one of its upvalues holds its own prototype)
    "fnfam_recursive",
    // section 129B.1: `CLOSURE` is recorded whatever instruction follows it (the open upvalues' later changes are lost)
    "closrec_any_next",
    // section 129B.1: the two captured values of a recorded `CLOSURE` are swapped
    "closrec_swap_vals",
    // section 129B.1: the function-entry head query of a side recording ignores the family member it belongs to (127B.1)
    "sidefnh_no_member",
    // section 129B.1: `fnineff` judges every function root of a never recursive prototype like a loop root (not only a loop that starts it)
    "fnineff_any_fn",
    // section 129B.1: an inherited upvalue of a recorded `CLOSURE` becomes a closed copy instead of the enclosing closure's shared `UpVal`
    "closrec_inherit_copy",
    // section 131B.2 (`hdrbar` bit 4): the peel across barriers is always built (no decision before, no memory of the head)
    "hdrbar_predict_never",
    // section 131B.2 (`hdrbar` bit 4): a head forgets that its peel across barriers was declined
    "hdrbar_nopeel_forgotten",
    // section 221 (`hdrbar` bit 5): the small-loop exemption is inert
    "hdrbar_small_never",
    // section 221 (`hdrbar` bit 5): a `gmatch` loop keeps its peel like any small loop
    "hdrbar_small_gmatch",
    // section 221 (`hdrbar` bit 5): a recording with presized insertions keeps its peel (and loses the presize)
    "hdrbar_small_presize",
    // section 221 (`hdrbar` bit 5): a head flushed before keeps its peel again
    "hdrbar_small_reflush",
    // section 131B.1 (`retf` bit 13): a side recording of a function-entry family unrolls the caller loop after a pop (R2) again
    "retf_caller_unroll",
    // section 131B.1 (`retf` bit 14): a function-entry family side recording pops into any caller continuation (no loop / short test)
    "retf_popcont_any",
    // section 120D (S1, `coent` bit 8): the switch trusts every yield frame (not only the yield row's `CIST_FASTY` frames)
    "cofasty_any",
    // section 120D (S1, `coent` bit 8): the trusted frame's wanted-value count is read as 1 (an expression yield gets no value)
    "cofasty_fw_one",
    // section 156J (`coswitch`): the hot switch ignores a hook of the coroutine's thread
    "coswitch_hook_ignored",
    // section 156J (`coswitch`): the hot switch does not test the C-call limit
    "coswitch_ccalls_skip",
    // section 156J (`coswitch`): the hot switch's common end does not look at a hook the coroutine set on the resumer
    "coswitch_rehook_skip",
    // section 120D (S3, `lfp`): two long strings with fingerprints count as different even when the fingerprints are equal
    "lfp_any_differ",
    // section 120D (S3, `lfp`): the PUC hash of a fingerprinted long string starts from the fingerprint instead of the seed
    "lfp_seed_raw",
    // section 120D (S3, `lfp`): the trace's fused long-string compare takes different fingerprints for equal strings
    "lfp_inline_eq",
    // section 120D (S4): the BMI2 variable shift shifts left for a negative count
    "bmi2_shift_dir",
    // section 121D (`t1ic`): the hit path of tier 1's constant-key inline cache does not check the cached node's key tag
    "t1ic_tag_skip",
    // section 121D (`t1ic`): the hit path of tier 1's constant-key inline cache does not compare the cached node's key
    "t1ic_key_skip",
    // section 121D (`coent` bit 9): the lean coroutine entry takes the yield exit for an error exit
    "coyx_as_error",
    // section 121D (`coent` bit 10): the yield switch stub does not test the callee's identity
    "coswitch_ident_skip",
    // section 121D (`coent` bit 10): the wrap switch stub does not look at a hook set by the coroutine
    "coswitch_hook_skip",
    // section 121D: the fast path of the traces' number concatenation interns a result longer than 40 bytes as a short string
    "concat_fast_len",
    // the recorder's folded `CONCAT` of constant strings does not pin its result
    "concat_fold_no_pin",
    // section 123F (`t1exit` bit 3): tier 1's out-of-line mixed integer / float leaf reads the operand as the inline leaf's type
    "t1cold_mixed_type",
    // section 128V: the recorder's head questions are never asked (the step table's block-head bit taken as clear everywhere)
    "sihead_all_skipped",
    // section 128V: the recorder's HREFK memo keeps an entry across a forwarding epoch (a barrier or a key insertion)
    "hrefk_memo_epoch_ignored",
    // section 135C.1: the loop pass takes a recorded snapshot as its own copy although a value it names moved in the pre-roll
    "loop4_snap_moved",
    // section 135C.2: a deferred exit stub is assembled at the first exit whatever `stubn` says
    "stubn_wait_ignored",
    // section 136Q (stage 1): a block head counts as a quiet step (the step table's loud bit is not set there): the head questions are skipped
    "quiet_heads",
    // section 136Q (stage 2): the forwarding chain walk passes over a may-alias store (a load is forwarded across a store that may change it)
    "fwdchain_may_ignored",
    // section 136X.2: an exit restored by the handler before its deferred stub is assembled is counted as a plain handler exit, not as the stub counts it
    "stubn_count_plain",
    // section 136X.3: the shape hash of a trace whose compile did not make it is never made at its flush (the identical-recompile rule misses it)
    "lazyhash_late_zero",
    // section 138P: the v3 forwarding treats a may-alias store as a must-alias one (forwards its value)
    "v3_fwd_may_as_must",
    // section 138P: the v3 CSE with a bound compares only the first operand
    "v3_cse_op1_only",
    // section 138P: the v3 snapshot merge ignores a guard emitted since the previous snapshot
    "v3_snap_merge_guard_ignored",
    // section 138P: the v3 back end does not store a spilled value to its slot at its definition
    "v3_spill_store_skip",
    // section 140I: the loop's writeback of a v3 trace omits its first slot
    "v3_writeback_skip",
    // section 140I: the exit description of a v3 snapshot puts an inlined frame's function slot one higher
    "v3_frame_slot_off",
    // section 140I: a v3 trace with inlined frames does not check the spare `CallInfo` nodes at its entry (TR6b)
    "v3_room_ci_skip",
    // section 141C: a v3 tail call swaps its first two arguments
    "v3_tail_args_swap",
    // section 141C: a v3 call or return wanting more results than it has does not nil-fill the rest
    "v3_nres_fill_skip",
    // section 141C: the v3 float `math.min` / `math.max` swap their operands (the NaN / tie results change)
    "v3_minmax_swap",
    // section 141C: the v3 integer `%` helper does not correct the remainder toward the divisor's sign
    "v3_imod_sign",
    // section 141C: a v3 table store does not exclude `__newindex` (no metatable guard)
    "v3_newindex_unguarded",
    // section 141C: the exit of a v3 snapshot of a `B == 0` consumer does not set `thread.top`
    "v3_top_exit_none",
    // section 141C: a v3 side trace's link to a traced head does not store the slots it wrote
    "v3_link_no_writeback",
    // section 142C: the v3 `table.insert` stores to `#t` instead of `#t + 1`
    "v3_tinsert_key_off",
    // section 136G: the recorder's field-key constant memo takes a slot's entry for any key
    "fkey_memo_bits_ignored",
    // section 136G: the recorder's integer constant memo takes a slot's entry for any integer
    "kint_memo_value_ignored",
    // section 136G: the small-keys cover's walk of the HREFK chain ends after the newest HREFK
    "skcover_walk_first_only",
    // section 136G: the forwarding's fast lookup of an HREFK load also runs with NEWREF / HREFV stores logged
    "rfwd_hrefk_fast_dyn",
    // section 132F (`RUSTYNAIL_JIT_ENC` bit 0): the direct encoder's `test r, r` for `cmp r, 0` tests the register against `rax`
    "cmp0_test_reg",
    // section 132F (`RUSTYNAIL_JIT_ENC` bit 1): the displacement of a tier-1 branch relaxed to `rel8` is taken from the start of the instruction
    "relax_disp_from_start",
    // section 141L: the v3 loop pass does not emit its first needed PHI (a loop-carried value keeps the pre-roll's value)
    "v3_loop_phi_drop",
    // section 141L: the snapshots copied into the v3 loop body leave out the loop snapshot's entries (slots not written yet in the iteration)
    "v3_loop_snap_nofallback",
    // section 141L: the v3 back end gives a PHI's right value the PHI register even when the left value is read after it
    "v3_phi_share_always",
    // section 141L: the v3 back end does not reload a live-in at the loop's top when the loop body expects it in another register
    "v3_livein_reload_skip",
    // section 141L: the v3 DCE does not keep the instructions that only snapshots reference
    "v3_dce_snap_ignored",
    // section 141L: an inline exit stub of a v3 trace stores a constant payload as a 32-bit immediate even when it does not fit
    "v3_istub_const_trunc",
    // section 141L: an inline exit stub of a v3 trace does not store the tag of a `nil` / `false` / `true` entry
    "v3_istub_pri_tag_skip",
    // section 141L: the fused loop tail of a v3 trace restores the loop count one too high on its exit path
    "v3_tail_undo_off",
    // section 141L: an exit of a v3 loop body with the chunked budget does not add the chunk's bias to the loop count
    "v3_bh_fixup_bias_skip",
    // section 143I: a v3 helper call evicts a loop's PHI registers instead of saving and restoring them (the loop with calls is undone)
    "v3_call_phi_evict",
    // section 143F: the float-array guard (`FARR`) of a v3 trace assembles to nothing
    "v3_farr_guard_skip",
    // section 143F: a v3 float-array load (`ALOADF`) takes a NaN payload for a float: an empty slot reads as a number
    "v3_aloadf_nan_skip",
    // section 143F: a v3 array store of a non-float does not clear the float-array bit of its table
    "v3_fclr_skip",
    // section 143F: the write barrier of a v3 array store (TBAR) assembles to nothing
    "v3_tbar_skip",
    // section 143F: the v3 alias rule takes two array keys with different bases for different slots
    "v3_alias_ofs_any",
    // section 143F: no snapshot of its own after a v3 array load or store (a later guard restores the state before the load)
    "v3_needsnap_skip",
    // section 143F: the lazy exit description of a v3 trace reads a constant one constant off
    "v3_lzexit_kbits_off",
    // section 151B.1 (`tbardedupe`): any earlier barrier of the table covers a later one (a white value stored after a non-white one keeps no barrier)
    "tbardedupe_any_value",
    // section 151B.1 (`tbardedupe`): a `POLL` / `BUDGET` does not end the region of the repeated-barrier facts (a barrier after a collector step is dropped)
    "tbardedupe_across_poll",
    // section 151B.2 (`arefhoist`): the body `AREF` is the pre-roll one although its index is not the same value (a loop-variant index)
    "arefhoist_any_index",
    // section 172AG (`new_table_arr`): the array-only table path is taken for a constructor with a hash size too (the table loses its hash part)
    "tnew_arr_drops_hash",
    // section 191AZ (`sinkside=3`): the replayed tables of a side trace are not sunk again when the trace ends at an exit / frame link (`off`), or when it has segments (`seg_off`)
    "sinkside3_off",
    "sinkside3_seg_off",
    // section 202BK: a frameless side trace that replays tables takes the old entry-failure path for a failing room check (no materialisation)
    "resink_room_entry_fail",
];

#[cfg(feature = "tr_mutants")]
fn names() -> &'static [String] {
    static N: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    N.get_or_init(|| {
        std::env::var("RUSTYNAIL_JIT_MUT")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Is mutant `name` active? `name` must be in [`NAMES`] (checked in debug builds).
#[cfg(feature = "tr_mutants")]
pub fn active(name: &str) -> bool {
    // (the registry check is a hash lookup: a linear scan of `NAMES` on every call cost a third of a debug child's time in the hot paths that
    // ask, e.g. `rt::hot_loop` / `loop_len_w`, and grew with every registered mutant until long `instruction_count_identity` jobs such as
    // `bm_next_ends` hit the 120 s child leash; section 77.18)
    #[cfg(debug_assertions)]
    {
        static REG: std::sync::OnceLock<std::collections::HashSet<&'static str>> =
            std::sync::OnceLock::new();
        debug_assert!(
            REG.get_or_init(|| NAMES.iter().copied().collect())
                .contains(name),
            "unregistered mutant {name}"
        );
    }
    names().iter().any(|n| n == name)
}

/// Is any mutant active?
#[cfg(feature = "tr_mutants")]
pub fn any_active() -> bool {
    !names().is_empty()
}

/// Is any mutant active? (Never, without the feature `tr_mutants`.)
#[cfg(not(feature = "tr_mutants"))]
#[inline(always)]
pub const fn any_active() -> bool {
    false
}

/// Is mutant `name` active? (Never, without the feature `tr_mutants`.)
#[cfg(not(feature = "tr_mutants"))]
#[inline(always)]
pub const fn active(_name: &str) -> bool {
    false
}

/// Apply the mutants that live in rn-core (`hooked_head_no_trap`, cfg `jit_trace_mut`): tests call this once per
/// process before running states.
#[cfg(feature = "tr_mutants")]
pub fn apply_vm_mutants() {
    rn_core::jit_hooks::set_mut_hooked_head_no_trap(active("hooked_head_no_trap"));
    rn_core::jit_hooks::set_mut_leave_trap_kept(active("leave_trap_kept"));
    rn_core::table::set_mut_tbl_move_meta_skip(active("tbl_move_meta_skip"));
    rn_core::carena::set_mut_carena(
        u8::from(active("carena_recycle_live")) | u8::from(active("carena_grow_any")) << 1,
    );
    rn_core::table::set_mut_tlib(
        u8::from(active("tmove_presize_holes"))
            | u8::from(active("tpop_meta_skip")) << 1
            | u8::from(active("gmplus_set_neg_skip")) << 2
            | u8::from(active("caseid_any")) << 3
            | u8::from(active("patsite_src_zero")) << 4
            | u8::from(active("patsite_refused_commit")) << 5
            | u8::from(active("tconcat_hole_skip")) << 6
            | u8::from(active("tconcat_sep_skip")) << 7,
    );
    rn_core::table::set_mut_farr(
        u8::from(active("farr_fill_skip"))
            | u8::from(active("farr_core_clear_skip")) << 1
            | u8::from(active("farr_grant_noscan")) << 2,
    );
    rn_core::table::set_mut_smallins(u8::from(active("smallins_order_swap")));
    rn_core::table::set_mut_grow(
        u8::from(active("growfast_key_any"))
            | u8::from(active("growfast_dense_skip")) << 1
            | u8::from(active("growfast_size_plus1")) << 2
            | u8::from(active("growfast_hashint_any")) << 3
            | u8::from(active("growfast_nil_skip")) << 4,
    );
    rn_core::table::set_mut_coalloc(
        u8::from(active("coalloc_free_hdr"))
            | u8::from(active("coalloc_moveout_count")) << 1
            | u8::from(active("coalloc_lastfree_off")) << 2
            | u8::from(active("mattpl_val_order")) << 3,
    );
    rn_core::table::set_mut_presize(u8::from(active("presize_no_free")));
    rn_core::table::set_mut_shape(
        u8::from(active("shape_stamp_not_bumped_on_newkey"))
            | u8::from(active("shape_collide_move_no_clear")) << 1
            | u8::from(active("shape_gc_deadkey_reuse")) << 2
            | u8::from(active("shape_weak_clear_skip")) << 3,
    );
    rn_core::jit_helpers::set_mut_c2_barrier_skip(active("c2setupval_barrier_skip"));
    rn_core::jit_helpers::set_mut_cowrap(active("t1cowrap_nres_off"));
    rn_core::jit_helpers::set_mut_mm_ret_nc_skip(active("mmret_nc_skip"));
    rn_core::jit_helpers::set_mut_mm_ret_flag_false(active("mmret_flag_false"));
    rn_core::jit_helpers::set_mut_mm_ret_arith_dst(active("armm_dst_off"));
    rn_core::string::set_mut_sfc_stale(active("sfc_stale_entry"));
    rn_core::string::set_mut_sfc_len_skip(active("sfc_len_skip"));
    rn_core::string::set_mut_promote_skip(active("promote_skip"));
    rn_core::string::set_mut_strtab_idx_raw(active("strtab_idx_raw"));
    rn_core::string::set_mut_chain_cmp_hash_only(active("chain_cmp_hash_only"));
    rn_core::string::set_mut_record_mainpos_raw(active("record_mainpos_raw"));
    rn_core::string::set_mut_promote_seed0(active("promote_seed0"));
    rn_core::string::set_mut_strtag_zero(active("strtag_zero"));
    rn_core::string::set_mut_strtag_shift(active("strtag_shift"));
    rn_core::string::set_mut_strtag_wide(active("strtag_wide"));
    rn_core::string::set_mut_bytetail_skip(active("bytetail_hi_byte_skip"));
    rn_core::string::set_mut_fp_any(active("lfp_any_differ"));
    rn_core::string::set_mut_fp_seed_raw(active("lfp_seed_raw"));
    rn_core::coro::set_mut_cofuse(
        u32::from(active("cofuse_room_skip"))
            | u32::from(active("cofuse_hook_ignored")) << 1
            | u32::from(active("cofuse_ncalls_skip")) << 2
            | u32::from(active("cofuse_finish_op_skip")) << 3
            | u32::from(active("cofuse_wanted_nil_skip")) << 4
            | u32::from(active("cofuse_results_room_skip")) << 5
            | u32::from(active("cofuse_prev_c_ignored")) << 6
            | u32::from(active("coyield_yieldable_skip")) << 7
            | u32::from(active("coyield_nargs_wrong")) << 8
            | u32::from(active("coyield_status_skip")) << 9
            | u32::from(active("coinl_err_as_ok")) << 10
            | u32::from(active("codirect_hook_ignored")) << 11
            | u32::from(active("codirect_true_skip")) << 12
            | u32::from(active("codirect_nil_pad_skip")) << 13
            | u32::from(active("codirect_rest_flag")) << 14
            | u32::from(active("costart_func_off")) << 15
            | u32::from(active("coyield_t1_nvals_off")) << 16
            | u32::from(active("cowsw_true_skip")) << 17
            | u32::from(active("cowsw_nil_pad_skip")) << 18
            | u32::from(active("cowsw_ncalls_skip")) << 19
            | u32::from(active("cofasty_any")) << 20
            | u32::from(active("cofasty_fw_one")) << 21
            | u32::from(active("coswitch_hook_ignored")) << 22
            | u32::from(active("coswitch_ccalls_skip")) << 23
            | u32::from(active("coswitch_rehook_skip")) << 24,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Section 77.18: the registry check of `active` (a hash lookup since the linear scan made debug children twice as slow) still rejects an
    /// unregistered name in debug builds, and still answers registered ones.
    #[cfg(all(feature = "tr_mutants", debug_assertions))]
    #[test]
    #[should_panic(expected = "unregistered mutant")]
    fn active_rejects_unregistered_names() {
        let _ = active(NAMES[0]);
        let _ = active(NAMES[NAMES.len() - 1]);
        let _ = active("no_such_mutant_77_18");
    }

    #[test]
    fn registry_is_the_frozen_list() {
        assert_eq!(NAMES.len(), 1299);
        let mut v = NAMES.to_vec();
        v.sort_unstable();
        v.dedup();
        assert_eq!(v.len(), NAMES.len(), "duplicate name");
        assert!(NAMES.iter().all(|n| n
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')));
        assert!(!active("snap_drop_last") || cfg!(feature = "tr_mutants"));
    }
}
