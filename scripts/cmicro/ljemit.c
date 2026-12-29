/* 138P S1/S2: LuaJIT's own emitter (lj_ir_set + lj_opt_fold: fold, CSE, forwarding) and snapshot builder
   (lj_snap_add) on the dot kernel's sequence. Usage: ljemit N MODE (MODE 0 emit, 1 snapshot). */
#define LUA_CORE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "lua.h"
#include "lauxlib.h"
#include "lualib.h"
#include "lj_obj.h"
#include "lj_str.h"
#include "lj_jit.h"
#include "lj_ir.h"
#include "lj_iropt.h"
#include "lj_snap.h"
#include "lj_dispatch.h"

static jit_State *J;
#define E(ot, a, b) (lj_ir_set(J, (ot), (a), (b)), tref_ref(lj_opt_fold(J)))

static void reset(void) {
  memset(&J->cur, 0, sizeof(GCtrace));
  J->cur.nins = J->cur.nk = REF_BASE;
  J->cur.ir = J->irbuf;
  J->cur.snap = J->snapbuf;
  J->cur.snapmap = J->snapmapbuf;
  J->guardemit.irt = 0;
  J->mergesnap = 0;
  J->needsnap = 0;
  memset(J->chain, 0, sizeof(J->chain));
  memset(J->slot, 0, sizeof(J->slot));
  lj_ir_set(J, IRT(IR_BASE, IRT_PGC), 0, 0);
  lj_ir_emit(J);
  for (int i = 0; i <= 2; i++) {
    IRIns *ir = &J->cur.ir[REF_NIL - i];
    ir->i = 0;
    ir->t.irt = (uint8_t)(IRT_NIL + i);
    ir->o = IR_KPRI;
    ir->prev = 0;
  }
  J->cur.nk = REF_TRUE;
}

static GCstr *sx, *sy, *sz, *sdot, *sidx;
static long nemit;
static IRRef fr[6], fv;

static int fi;
static IRRef field(IRRef tab, GCstr *k, int slot, IRType t) {
  IRRef hm = E(IRTI(IR_FLOAD), tab, IRFL_TAB_HMASK);
  E(IRTGI(IR_EQ), hm, lj_ir_kint(J, 3));
  IRRef nd = E(IRT(IR_FLOAD, IRT_PGC), tab, IRFL_TAB_NODE);
  IRRef kk = lj_ir_kslot(J, lj_ir_kstr(J, k), slot);
  IRRef hr = E(IRTG(IR_HREFK, IRT_PGC), nd, kk);
  nemit += 5;
  fr[fi++ % 6] = hr;
  return E(IRTG(IR_HLOAD, t), hr, 0);
}

static void seq(void) {
  IRRef i1 = E(IRTI(IR_SLOAD), 7, IRSLOAD_CONVERT | IRSLOAD_INHERIT);
  IRRef a = E(IRTG(IR_SLOAD, IRT_TAB), 4, IRSLOAD_TYPECHECK);
  IRRef h = E(IRT(IR_HREF, IRT_PGC), a, lj_ir_kstr(J, sdot));
  E(IRTG(IR_EQ, IRT_PGC), h, lj_ir_kkptr(J, niltvg(J2G(J))));
  IRRef mt = E(IRT(IR_FLOAD, IRT_TAB), a, IRFL_TAB_META);
  E(IRTG(IR_NE, IRT_TAB), mt, lj_ir_knull(J, IRT_TAB));
  IRRef hm = E(IRTI(IR_FLOAD), mt, IRFL_TAB_HMASK);
  E(IRTGI(IR_EQ), hm, lj_ir_kint(J, 1));
  IRRef nd = E(IRT(IR_FLOAD, IRT_PGC), mt, IRFL_TAB_NODE);
  IRRef hr = E(IRTG(IR_HREFK, IRT_PGC), nd, lj_ir_kslot(J, lj_ir_kstr(J, sidx), 0));
  IRRef cls = E(IRTG(IR_HLOAD, IRT_TAB), hr, 0);
  hm = E(IRTI(IR_FLOAD), cls, IRFL_TAB_HMASK);
  E(IRTGI(IR_EQ), hm, lj_ir_kint(J, 1));
  nd = E(IRT(IR_FLOAD, IRT_PGC), cls, IRFL_TAB_NODE);
  hr = E(IRTG(IR_HREFK, IRT_PGC), nd, lj_ir_kslot(J, lj_ir_kstr(J, sdot), 1));
  IRRef fn = E(IRTG(IR_HLOAD, IRT_FUNC), hr, 0);
  IRRef b = E(IRTG(IR_SLOAD, IRT_TAB), 5, IRSLOAD_TYPECHECK);
  E(IRTG(IR_EQ, IRT_FUNC), fn, lj_ir_kgc(J, obj2gco(sdot), IRT_FUNC));
  nemit += 18;
  IRRef ax = field(a, sx, 2, IRT_NUM), bx = field(b, sx, 2, IRT_NUM);
  IRRef m1 = E(IRTN(IR_MUL), bx, ax);
  IRRef ay = field(a, sy, 1, IRT_NUM), by = field(b, sy, 1, IRT_NUM);
  IRRef m2 = E(IRTN(IR_MUL), by, ay);
  IRRef s1 = E(IRTN(IR_ADD), m2, m1);
  IRRef az = field(a, sz, 3, IRT_NUM), bz = field(b, sz, 3, IRT_NUM);
  IRRef m3 = E(IRTN(IR_MUL), bz, az);
  IRRef s2 = E(IRTN(IR_ADD), m3, s1);
  IRRef acc = E(IRTG(IR_SLOAD, IRT_NUM), 6, IRSLOAD_TYPECHECK);
  IRRef s3 = E(IRTN(IR_ADD), acc, s2);
  IRRef i2 = E(IRTI(IR_ADD), i1, lj_ir_kint(J, 1));
  E(IRTGI(IR_LE), i2, lj_ir_kint(J, 100000));
  nemit += 9;
  fv = s3;
  J->slot[6] = s3;
  J->slot[7] = i2;
}

int main(int argc, char **argv) {
  long n = argc > 1 ? atol(argv[1]) : 0;
  int mode = argc > 2 ? atoi(argv[2]) : 0;
  lua_State *L = luaL_newstate();
  luaL_openlibs(L);
  J = L2J(L);
  J->L = L;
  sx = lj_str_newz(L, "x");
  sy = lj_str_newz(L, "y");
  sz = lj_str_newz(L, "z");
  sdot = lj_str_newz(L, "dot");
  sidx = lj_str_newz(L, "__index");
  reset();
  seq();
  if (mode == 0 || mode == 2 || mode == 3) {
    for (long i = 0; i < n; i++) {
      reset();
      if (mode != 2) { fi = 0; seq(); }
      if (mode == 3) { for (int q = 0; q < 6; q++) E(IRTG(IR_HLOAD, IRT_NUM), fr[q], 0); E(IRT(IR_HSTORE, IRT_NIL), fr[0], fv); for (int q = 0; q < 4; q++) E(IRTG(IR_HLOAD, IRT_NUM), fr[q], 0); }
    }
    printf("emissions per seq %ld, nins %d, nk %d\n", nemit / (n + 1), (int)(J->cur.nins - REF_BASE),
           (int)(REF_BIAS - J->cur.nk));
  } else {
    /* a frame of 15 slots: 12 unmodified SLOADs (skipped) + 3 modified; a guard between snapshots (no merge) */
    for (int s = 0; s < 15; s++) J->slot[s + 2] = E(IRTG(IR_SLOAD, IRT_NUM), s + 2, IRSLOAD_TYPECHECK);
    J->slot[3] = E(IRTN(IR_ADD), J->slot[3], J->slot[4]);
    J->slot[7] = E(IRTN(IR_ADD), J->slot[7], J->slot[8]);
    J->slot[12] = E(IRTN(IR_ADD), J->slot[12], J->slot[3]);
    J->baseslot = 1 + LJ_FR2;
    J->base = J->slot + J->baseslot;
    J->maxslot = 15;
    J->framedepth = 0;
    long nsnap = 0;
    for (long i = 0; i < n; i++) {
      J->cur.nsnap = 0;
      J->cur.nsnapmap = 0;
      for (int k = 0; k < 8; k++) {
        J->guardemit.irt = IRT_GUARD;
        J->mergesnap = 1;
        if (J->cur.nsnap) J->cur.snap[J->cur.nsnap - 1].ref = 0;
        lj_snap_add(J);
        nsnap++;
      }
    }
    printf("snapshots %ld, nent %d nslots %d\n", nsnap, J->cur.snap[0].nent, J->cur.snap[0].nslots);
  }
  return 0;
}
