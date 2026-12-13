# Subsets one variable font for Lighter (run by `cargo xtask fonts`; reads a JSON job on stdin).
#
# Subset first, then limit the axis ranges: that order (with fontTools 4.69.1) reproduces the
# committed assets/fonts files byte for byte. head.modified is pinned by the lock so the output
# does not depend on when it was generated.
import io
import json
import sys

import fontTools
from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer

# Seconds between the font clock's epoch (1904-01-01) and the Unix epoch.
MAC_EPOCH_OFFSET = 2082844800


def main():
    job = json.load(sys.stdin)
    font = TTFont(job["source"], recalcTimestamp=False)

    options = subset.Options()
    options.layout_features = job["features"]
    options.name_IDs = ["*"]
    options.hinting = False
    options.notdef_outline = False
    subsetter = subset.Subsetter(options)
    subsetter.populate(unicodes=subset.parse_unicodes(",".join(job["unicodes"])))
    subsetter.subset(font)

    buffer = io.BytesIO()
    font.save(buffer)
    font = TTFont(io.BytesIO(buffer.getvalue()), recalcTimestamp=False)
    limits = {tag: (float(lo), float(hi)) for tag, (lo, hi) in job["axes"].items()}
    font = instancer.instantiateVariableFont(font, limits)
    buffer = io.BytesIO()
    font.save(buffer)
    instanced = buffer.getvalue()

    for output in job["outputs"]:
        out = TTFont(io.BytesIO(instanced), recalcTimestamp=False)
        out["head"].modified = output["modified_unix"] + MAC_EPOCH_OFFSET
        out.flavor = output["flavor"]
        out.save(output["path"])
    print(fontTools.version)


if __name__ == "__main__":
    main()
