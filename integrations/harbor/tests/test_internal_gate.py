import base64
import subprocess
import tomllib
from pathlib import Path


def test_internal_gate_has_three_tasks_in_each_category() -> None:
    tasks_root = Path(__file__).parents[1] / "internal_gate" / "tasks"
    tasks = sorted(path for path in tasks_root.iterdir() if path.is_dir())
    assert len(tasks) == 24
    categories: dict[str, int] = {}
    for task in tasks:
        category = task.name.split("__", 1)[0]
        categories[category] = categories.get(category, 0) + 1
        assert (task / "instruction.md").read_text().strip()
        config = tomllib.loads((task / "task.toml").read_text())
        assert config["environment"]["workdir"] == "/app"
        assert config["agent"]["timeout_sec"] == 300.0
        dockerfile = (task / "environment" / "Dockerfile").read_text()
        encoded = dockerfile.split("RUN printf %s ", 1)[1].split(" ", 1)[0]
        assert base64.b64decode(encoded, validate=True)
        assert dockerfile.count("\n") == 4
        for script in (task / "tests" / "test.sh", task / "solution" / "solve.sh"):
            subprocess.run(["bash", "-n", str(script)], check=True)
    assert len(categories) == 8
    assert set(categories.values()) == {3}
