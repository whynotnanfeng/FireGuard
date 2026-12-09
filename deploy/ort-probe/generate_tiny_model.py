"""生成 ORT 冒烟探针用的极小 ONNX 模型（Identity，输入输出均为 [1,3,8,8] float）。

产物 tiny.onnx 已随仓库提交；仅在需要调整输入形状时重新生成：
    python deploy/ort-probe/generate_tiny_model.py
"""

from pathlib import Path

import onnx
from onnx import TensorProto, helper


def main() -> None:
    graph = helper.make_graph(
        [helper.make_node("Identity", ["input"], ["output"])],
        "fg_ort_probe",
        [helper.make_tensor_value_info("input", TensorProto.FLOAT, [1, 3, 8, 8])],
        [helper.make_tensor_value_info("output", TensorProto.FLOAT, [1, 3, 8, 8])],
    )
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 13)])
    model.ir_version = 8
    out = Path(__file__).with_name("tiny.onnx")
    onnx.save(model, out)
    print(f"wrote {out} ({out.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
