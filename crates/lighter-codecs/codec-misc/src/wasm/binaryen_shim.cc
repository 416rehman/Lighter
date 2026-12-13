#include "codec-misc/src/wasm/binaryen_shim.h"

#include <stdexcept>
#include <string>
#include <vector>

#include "parsing.h"
#include "pass.h"
#include "wasm-binary.h"
#include "wasm-validator.h"
#include "wasm.h"

namespace lighter_binaryen {

rust::Vec<std::uint8_t> optimize(rust::Slice<const std::uint8_t> input, std::uint32_t features,
                                 std::int32_t optimize_level, std::int32_t shrink_level, bool debug_info) {
  try {
    wasm::Module module;
    std::vector<char> bytes(input.begin(), input.end());
    {
      // Same reader setup as wasm-opt's ModuleReader::readBinaryData, minus the file system.
      wasm::WasmBinaryReader reader(module, wasm::FeatureSet(features), bytes);
      reader.setDebugInfo(debug_info);
      reader.setDWARF(false);
      reader.read();
    }

    wasm::PassOptions options;
    options.optimizeLevel = optimize_level;
    options.shrinkLevel = shrink_level;
    options.debugInfo = debug_info;
    if (!wasm::WasmValidator().validate(module, options)) {
      throw std::runtime_error("binaryen considers the module invalid");
    }
    {
      wasm::PassRunner runner(&module, options);
      runner.addDefaultOptimizationPasses();
      runner.run();
    }

    wasm::BufferWithRandomAccess buffer;
    wasm::WasmBinaryWriter writer(&module, buffer, options);
    writer.setNamesSection(debug_info);
    writer.write();

    rust::Vec<std::uint8_t> out;
    out.reserve(buffer.size());
    for (std::uint8_t byte : buffer) {
      out.push_back(byte);
    }
    return out;
  } catch (const wasm::ParseException& e) {
    throw std::runtime_error("binaryen could not read the module: " + e.text);
  } catch (const std::exception& e) {
    throw std::runtime_error(std::string("binaryen failed: ") + e.what());
  } catch (...) {
    throw std::runtime_error("binaryen failed with an unknown error");
  }
}

}  // namespace lighter_binaryen
