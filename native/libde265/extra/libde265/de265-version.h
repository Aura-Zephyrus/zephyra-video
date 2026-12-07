/*
 * H.265 video codec.
 * Copyright (c) 2013-2014 struktur AG, Dirk Farin <farin@struktur.de>
 *
 * This file is part of libde265.  LGPL-3.0-or-later; see COPYING.
 *
 * Forwarding shim ONLY.  The version macros used to be duplicated here
 * ("1.0.15" / 0x01001500), while the vendored libde265/de265-version.h is
 * the single source of truth (and the one the Rust build includes).
 * Legacy makefiles put `extra/` on the include path, so keep this path
 * working by redirecting to that vendored copy.
 *
 * No include guard here on purpose: the vendored header owns LIBDE265_VERSION_H.
 */
#include "../../libde265/de265-version.h"
