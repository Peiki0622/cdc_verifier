# Third-Party Notices

This qualification corpus includes unmodified RTL test fixtures imported from the following
open-source CDC projects, pinned to exact upstream commits and imported reproducibly via
`corpus/tools/import_external.py`.

---

## 1. `rtl-buddy/rtl-buddy-cdc`

- **Repository**: <https://github.com/rtl-buddy/rtl-buddy-cdc>
- **Pinned Commit**: `4325532c08933781e063868a724a81d4748c5d8c`
- **Local Directory**: `corpus/external/rbcdc/`
- **License**: BSD-3-Clause
- **Modifications**:
  - Copied only fixture RTL (`.sv`), upstream SDC (`.sdc`), and fixture `README.md` into per-fixture subdirectories.
  - RTL and SDC contents are **unmodified**.
  - Added `case.json` metadata per fixture and `corpus/external/rbcdc/EXCLUDED.md` documenting fixtures not imported (upstream hierarchical blackbox-abstraction parity tests, comment-pragma tests, Tcl-loop SDC tests, and internal gate-primitive RTL).
  - Upstream rule IDs are mapped to `cdc_verifier`'s rule catalog via `corpus/rule_map.json`; any intentional semantic difference is recorded in `origin.mapping_override` inside each `case.json`.

### BSD 3-Clause License Text

```text
BSD 3-Clause License

Copyright (c) 2026 Loh Zhi-Hern

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

---

## 2. `jyrj/crux`

- **Repository**: <https://github.com/jyrj/crux>
- **Pinned Commit**: `692460bd3c562415ca4e1a33fa85274d26880609`
- **Local Directory**: `corpus/external/crux/`
- **License**: Apache-2.0
- **Modifications**:
  - Copied `tests/designs/*.v` unmodified into `corpus/external/crux/<design>/<design>.v`.
  - Copied upstream `tests/constraints/realistic_soc.sdc` and `tests/constraints/engineer_scenario.sdc` unmodified as `design.sdc` for those two designs.
  - Because upstream `crux` infers clocks by signal name for the remaining 12 designs and does not ship SDC files for them, `cdc_verifier` authored minimal declarative `design.sdc` files declaring the clocks, asynchronous clock groups, and input delays (marked with a header comment in each `design.sdc`).
  - Converted `tests/waivers/realistic_soc.yaml` into `cdc_verifier`'s `waivers.yaml` schema for `crux.realistic_soc`.
  - Added `case.json` metadata per design.

### Apache License 2.0 Notice

```text
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```
