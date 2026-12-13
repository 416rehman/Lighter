#pragma once

#include <cstdint>

#include "rust/cxx.h"

namespace lighter_binaryen {

// Reads a core module with exactly `features` (Binaryen FeatureSet bits; the module's
// target_features section may add more), runs wasm-opt's default pipeline at the given levels
// and returns the new binary. Throws std::runtime_error with a readable message on failure.
rust::Vec<std::uint8_t> optimize(rust::Slice<const std::uint8_t> input, std::uint32_t features,
                                 std::int32_t optimize_level, std::int32_t shrink_level, bool debug_info);

}  // namespace lighter_binaryen
