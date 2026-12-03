// smoke.cpp — minimal C++ consumer of the mtw C ABI.
//
// Proves that the committed mtw.h + the staticlib link and behave from a
// real consumer's perspective: open an oracle MTW, read counts, names, one
// numeric column, the missing mask, one text cell, extrema/decimals, the
// metadata JSON, then close.
//
// Build (Linux, from the repository root):
//   g++ -std=c++17 -I crates/mtw-ffi crates/mtw-ffi/smoke/smoke.cpp \
//       target/<profile>/libmtw_ffi.a -lpthread -ldl -lm -o smoke
// Run: ./smoke <file.mtw|file.mpj|file.mtp>
//
// Exit 0 = everything read as expected; non-zero = the failing step.

#include "mtw.h"

#include <cmath>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

namespace {

int fail(const char* what) {
    std::fprintf(stderr, "SMOKE FAIL: %s (last error: %s)\n", what,
                 mtw_last_error_message());
    return 1;
}

}  // namespace

int main(int argc, char** argv) {
    if (argc < 2) {
        std::fprintf(stderr, "usage: smoke <file.mtw|file.mpj|file.mtp>\n");
        return 2;
    }

    // ---- open ------------------------------------------------------------
    MtwDoc* doc = mtw_open(argv[1]);
    if (doc == nullptr) {
        return fail("mtw_open");
    }

    // ---- document-level facts -------------------------------------------
    const int32_t kind = mtw_doc_kind(doc);
    if (kind < 0) return fail("mtw_doc_kind");
    const int32_t version = mtw_doc_format_version(doc);
    if (version < 0) return fail("mtw_doc_format_version");
    const int32_t sheets = mtw_worksheet_count(doc);
    if (sheets < 1) return fail("mtw_worksheet_count");
    const int32_t objects = mtw_object_count(doc);
    if (objects < 0) return fail("mtw_object_count");
    std::printf("kind=%d format_version=%d sheets=%d objects=%d\n", kind,
                version, sheets, objects);

    // ---- sheet 0 ---------------------------------------------------------
    char* sheet_name = mtw_worksheet_name(doc, 0);
    if (sheet_name == nullptr) return fail("mtw_worksheet_name");
    const int32_t rows = mtw_row_count(doc, 0);
    const int32_t cols = mtw_column_count(doc, 0);
    if (rows < 0 || cols < 1) return fail("row/column counts");
    std::printf("sheet0 name=\"%s\" rows=%d cols=%d\n", sheet_name, rows, cols);
    mtw_free(sheet_name);

    // ---- per-column facts; read one numeric + one text column ------------
    bool read_numeric_ok = false;
    bool read_text_ok = false;
    for (int32_t c = 0; c < cols; ++c) {
        char* name = mtw_column_name(doc, 0, c);
        if (name == nullptr) return fail("mtw_column_name");
        const int32_t kind_c = mtw_column_kind(doc, 0, c);
        const int32_t row_count = mtw_column_row_count(doc, 0, c);
        const int32_t stored = mtw_column_stored_count(doc, 0, c);
        if (kind_c < 0 || row_count < 0 || stored < 0) return fail("column facts");
        std::printf("  col %d \"%s\" kind=%d rows=%d stored=%d", c, name,
                    kind_c, row_count, stored);
        if (kind_c == 1) {
            const int32_t decimals = mtw_column_decimals(doc, 0, c);
            double lo = 0.0, hi = 0.0;
            const int32_t ex = mtw_column_extrema(doc, 0, c, &lo, &hi);
            std::printf(" decimals=%d extrema=%d", decimals, ex);
        }
        std::printf("\n");
        mtw_free(name);

        if (kind_c == 1 && !read_numeric_ok) {
            std::vector<double> vals(static_cast<size_t>(row_count), 0.0);
            const int32_t rc =
                mtw_read_numeric(doc, 0, c, vals.data(), row_count);
            if (rc != 0) return fail("mtw_read_numeric");
            std::vector<uint8_t> mask(static_cast<size_t>(row_count), 0);
            if (mtw_missing_mask(doc, 0, c, mask.data(), row_count) != 0)
                return fail("mtw_missing_mask");
            int32_t non_missing = 0;
            double first = std::nan("");
            for (int32_t r = 0; r < row_count; ++r) {
                if (mask[r] == 0) {
                    ++non_missing;
                    if (std::isnan(first)) first = vals[r];
                } else if (!std::isnan(vals[r])) {
                    return fail("missing row is not NaN");
                }
            }
            std::printf("  read numeric col %d: %d/%d non-missing, first=%g\n",
                        c, non_missing, row_count, first);
            read_numeric_ok = true;
        }
        if (kind_c == 2 && !read_text_ok && row_count > 0) {
            const char* cell = mtw_read_text_cell(doc, 0, c, 0);
            if (cell == nullptr) return fail("mtw_read_text_cell");
            std::printf("  read text col %d cell(0)=\"%.40s\"\n", c, cell);
            read_text_ok = true;
        }
    }

    // ---- metadata JSON ----------------------------------------------------
    char* json = mtw_metadata_json(doc);
    if (json == nullptr) return fail("mtw_metadata_json");
    const size_t json_len = std::strlen(json);
    std::printf("metadata json: %zu bytes, first=%.30s\n", json_len, json);
    mtw_free(json);

    // ---- close ------------------------------------------------------------
    mtw_close(doc);
    mtw_close(nullptr);  // NULL-safe no-op
    mtw_free(nullptr);   // NULL-safe no-op

    std::printf("SMOKE OK\n");
    return 0;
}
