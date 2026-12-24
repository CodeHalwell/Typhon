from __future__ import annotations

import ast
import dataclasses
import json
import os

from anthropic import Anthropic

type ToolCall = WeatherCall | CalcCall | UnknownCall


@dataclasses.dataclass(slots=True)
class WeatherCall:
    city: str


@dataclasses.dataclass(slots=True)
class CalcCall:
    expression: str


@dataclasses.dataclass(slots=True)
class UnknownCall:
    name: str


TOOLS: list[dict[str, object]] = [
    {
        "name": "get_weather",
        "description": "Get the current temperature (Celsius) for a city.",
        "input_schema": {
            "type": "object",
            "properties": {
                "city": {"type": "string", "description": "city name, e.g. Paris"}
            },
            "required": ["city"],
        },
    },
    {
        "name": "calculate",
        "description": "Evaluate a basic arithmetic expression.",
        "input_schema": {
            "type": "object",
            "properties": {
                "expression": {"type": "string", "description": "e.g. (2 + 3) * 4"}
            },
            "required": ["expression"],
        },
    },
]


def get_weather(city: str) -> str:
    fake: dict[str, int] = {"paris": 19, "london": 14, "lagos": 31, "tokyo": 22}
    temp: int | None = fake.get(city.lower())
    if temp is None:
        return json.dumps({"city": city, "error": "unknown"})
    return json.dumps({"city": city, "temperature_c": temp})


def _eval_arith(node: object) -> float:
    if True:
        if isinstance(node, ast.Constant):
            v = node.value
            if isinstance(v, bool):
                raise ValueError("booleans are not numbers")
            if isinstance(v, int) or isinstance(v, float):
                return float(v)
            raise ValueError(f"non-numeric constant: {v!r}")
        if isinstance(node, ast.BinOp):
            left: float = _eval_arith(node.left)
            right: float = _eval_arith(node.right)
            if isinstance(node.op, ast.Add):
                return left + right
            if isinstance(node.op, ast.Sub):
                return left - right
            if isinstance(node.op, ast.Mult):
                return left * right
            if isinstance(node.op, ast.Div):
                return left / right
            raise ValueError(f"forbidden operator: {type(node.op).__name__}")
        if isinstance(node, ast.UnaryOp):
            if isinstance(node.op, ast.USub):
                return -_eval_arith(node.operand)
            if isinstance(node.op, ast.UAdd):
                return _eval_arith(node.operand)
            raise ValueError(f"forbidden unary op")
        raise ValueError(f"forbidden node: {type(node).__name__}")
    raise RuntimeError("unreachable")


def calculate(expression: str) -> str:
    try:
        tree = ast.parse(expression, mode="eval")
        return json.dumps({"result": _eval_arith(tree.body)})
    except (SyntaxError, ValueError, ZeroDivisionError) as e:
        return json.dumps({"error": str(e)})


def dispatch(name: str, args: dict[str, object]) -> str:
    if name == "get_weather":
        city = args.get("city")
        if not isinstance(city, str):
            return json.dumps({"error": "city must be a string"})
        return get_weather(city)
    if name == "calculate":
        expr = args.get("expression")
        if not isinstance(expr, str):
            return json.dumps({"error": "expression must be a string"})
        return calculate(expr)
    return json.dumps({"error": f"unknown tool: {name}"})


def run_loop(client: Anthropic, question: str, max_turns: int = 5) -> str:
    messages: list[dict[str, object]] = [{"role": "user", "content": question}]
    turn: int = 0
    while turn < max_turns:
        resp = client.messages.create(
            model="claude-opus-4-7",
            max_tokens=1024,
            system="Use tools when helpful. Reply concisely.",
            tools=TOOLS,
            messages=messages,
        )
        messages.append({"role": "assistant", "content": resp.content})
        if resp.stop_reason != "tool_use":
            text_parts: list[str] = []
            for text_block in resp.content:
                if text_block.type == "text":
                    text_parts.append(text_block.text)
            return "".join(text_parts)
        tool_results: list[dict[str, object]] = []
        for tool_block in resp.content:
            if tool_block.type == "tool_use":
                result_text: str = dispatch(tool_block.name, dict(tool_block.input))
                tool_results.append(
                    {
                        "type": "tool_result",
                        "tool_use_id": tool_block.id,
                        "content": result_text,
                    }
                )
        messages.append({"role": "user", "content": tool_results})
        turn = turn + 1
    return "[gave up after max turns]"


def main() -> None:
    key: str | None = os.environ.get("ANTHROPIC_API_KEY")
    if key is None or not key.strip():
        print("ANTHROPIC_API_KEY not set — skipping")
        return
    client: Anthropic = Anthropic(api_key=key)
    q1: str = "What is the weather in Paris, and what is 12 * (3 + 4)?"
    print(run_loop(client, q1))


if __name__ == "__main__":
    main()
