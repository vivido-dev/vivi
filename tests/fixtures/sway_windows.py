"""Read the mapped playback windows from the fixture compositor's tree."""
import json
import os
import subprocess


def visible_rectangles(pids):
    tree = json.loads(subprocess.check_output(
        ["swaymsg", "-s", os.environ["SWAYSOCK"], "-r", "-t", "get_tree"], text=True, timeout=5
    ))
    nodes = [tree]
    rectangles = []
    owners = []
    while nodes:
        node = nodes.pop()
        nodes.extend(node.get("nodes", []))
        nodes.extend(node.get("floating_nodes", []))
        if node.get("type") not in ("con", "floating_con") or node.get("pid") not in pids:
            continue
        rect = node["rect"]
        if not node.get("visible") or rect["width"] <= 0 or rect["height"] <= 0:
            raise RuntimeError("Sway reports a hidden or empty playback window")
        owners.append(node["pid"])
        rectangles.append({key: rect[key] for key in ("x", "y", "width", "height")})
    if sorted(owners) != sorted(pids):
        raise RuntimeError("Sway must show one playback window for each presenter")
    for index, a in enumerate(rectangles):
        for b in rectangles[:index]:
            if (max(a["x"], b["x"]) < min(a["x"] + a["width"], b["x"] + b["width"])
                    and max(a["y"], b["y"]) < min(a["y"] + a["height"], b["y"] + b["height"])):
                raise RuntimeError("playback windows overlap on the private output")
    return sorted(rectangles, key=lambda rect: (rect["x"], rect["y"]))
