from __future__ import annotations

from typing import Iterator


def take[T](src: Iterator[T], n: int) -> list[T]:
    out: list[T] = []
    if n <= 0:
        return out
    for x in src:
        out.append(x)
        if len(out) == n:
            break
    return out


def naturals() -> Iterator[int]:
    n: int = 1
    while True:
        yield n
        n = n + 1


def evens() -> Iterator[int]:
    for n in naturals():
        if n % 2 == 0:
            yield n


def windowed[T](xs: list[T], size: int) -> Iterator[list[T]]:
    if size <= 0:
        raise ValueError("window size must be positive")
    i: int = 0
    while i + size <= len(xs):
        yield xs[i : i + size]
        i = i + 1


def chunked[T](xs: list[T], size: int) -> Iterator[list[T]]:
    if size <= 0:
        raise ValueError("chunk size must be positive")
    i: int = 0
    while i < len(xs):
        yield xs[i : i + size]
        i = i + size


def main() -> None:
    print("first 5 naturals:", take(naturals(), 5))
    print("first 5 evens:   ", take(evens(), 5))
    data: list[int] = [1, 2, 3, 4, 5, 6, 7]
    print("windowed(3):     ", list(windowed(data, 3)))
    print("chunked(3):      ", list(chunked(data, 3)))


if __name__ == "__main__":
    main()
