"""Arena UTF-8 deduplicada compartida por todos los exportadores binarios."""

from __future__ import annotations


class ArenaStrings:
    """Almacena cadenas UTF-8 contiguas y deduplicadas retornando `(offset, length)`."""

    __slots__ = ("_buf", "_map")

    def __init__(self) -> None:
        self._buf = bytearray()
        self._map: dict[str, tuple[int, int]] = {}

    def add(self, text: str) -> tuple[int, int]:
        if not text:
            return 0, 0
        hit = self._map.get(text)
        if hit is not None:
            return hit
        enc = text.encode("utf-8")
        off = len(self._buf)
        ln = len(enc)
        self._buf.extend(enc)
        val = (off, ln)
        self._map[text] = val
        return val

    def raw(self) -> bytes:
        return bytes(self._buf)

    def __len__(self) -> int:
        return len(self._buf)

