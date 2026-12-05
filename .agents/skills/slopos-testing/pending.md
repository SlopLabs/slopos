# Not yet in the docs

- **Host tools have one list.** `scripts/host_tools.txt` names every tool a
  recipe runs that the tree does not build, and the package that carries it
  on each system: a column apiece for arch, debian, fedora, brew and slopos.
  A cell is a package, `-` where the system has none yet, or `~` where the
  system does not run the step that needs it. No row and no recipe is written
  for one system, so what SlopOS lacks to run a recipe is a `-` cell and
  `just doctor` in the guest lists it.
- **A recipe checks before it builds.** A recipe that builds, boots or tests
  depends on `(_need "<recipe>")` after `_host` or `_slopos`. It runs
  `scripts/host_tools.sh need`, which reports every missing tool at once with
  the one command that installs them, and exits 1. A recipe no `recipes` row
  lists is exit 2. A new recipe joins a row; a new tool takes a row.
- **A script holds its own tools** with `host_tools.sh require <who>
  <tool>...`, never a bare `command -v ... || die`. It probes even a `~`
  tool, since the script is about to run it. The LLVM set is still resolved
  by `cxx_host_tools.sh`, which the `clang` row's probe calls, and Go's floor
  is the `go` row's probe.
- **`just doctor`** prints every tool, the install command, and the recipes
  each missing tool blocks. `just setup` ends with it and no longer fails
  without Go.
- **CI installs from the list.** The setup action's `needs:` input names the
  lane's recipe and installs `host_tools.sh packages <recipe>`; `apt:` is
  only for what no recipe asks for (`ccache`).
- Pages to bring up: `getting-started/quickstart` (the per-platform install
  lines), `getting-started/troubleshooting` (the "host tool is missing"
  table quotes messages that now read `<script>: N host tools missing`, and
  `just setup` no longer stops on Go), `getting-started/build-test-recipes`
  (`just doctor`, `_need`).
