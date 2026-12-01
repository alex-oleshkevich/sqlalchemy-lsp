#!/usr/bin/env python3
"""Generate the `large-workspace` fixture (E17 §5, E01 §8 performance budgets).

A deterministic, lint-clean SQLAlchemy workspace: ``--files`` model files with
one model each (``--columns`` columns, a foreign key and a relationship to the
previous model), plus an Alembic chain of ``--revisions`` migrations, plus one
deliberately broken file (``models/m_broken.py``, an unknown foreign-key table)
so a test can wait for a known finding.

    python scripts/gen_large_workspace.py --out /tmp/large --files 1000
"""

from __future__ import annotations

import argparse
import pathlib

BASE = '''from __future__ import annotations

from sqlalchemy import MetaData
from sqlalchemy.orm import DeclarativeBase

NAMING = {
    "ix": "ix_%(column_0_label)s",
    "uq": "uq_%(table_name)s_%(column_0_name)s",
    "ck": "ck_%(table_name)s_%(constraint_name)s",
    "fk": "fk_%(table_name)s_%(column_0_name)s_%(referred_table_name)s",
    "pk": "pk_%(table_name)s",
}


class Base(DeclarativeBase):
    metadata = MetaData(naming_convention=NAMING)
'''

MODEL = '''from __future__ import annotations

from sqlalchemy import ForeignKey, String
from sqlalchemy.orm import Mapped, mapped_column, relationship

from .base import Base


class M{i:05d}(Base):
    """Generated model {i}."""

    __tablename__ = "t{i:05d}"
    id: Mapped[int] = mapped_column(primary_key=True)
{prev_fk}{columns}{prev_rel}
    def __repr__(self) -> str:
        return f"M{i:05d}(id={{self.id!r}})"
'''

BROKEN = '''from __future__ import annotations

from sqlalchemy import ForeignKey
from sqlalchemy.orm import Mapped, mapped_column

from .base import Base


class MBroken(Base):
    __tablename__ = "t_broken"
    id: Mapped[int] = mapped_column(primary_key=True)
    owner_id: Mapped[int] = mapped_column(ForeignKey("does_not_exist.id"))

    def __repr__(self) -> str:
        return f"MBroken(id={self.id!r})"
'''

REVISION = '''"""revision {k}"""
import sqlalchemy as sa
from alembic import op

revision = "r{k:05d}"
down_revision = {down}
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.create_table(
        "mig{k:05d}",
        sa.Column("id", sa.Integer(), primary_key=True),
    )
    op.add_column("mig{k:05d}", sa.Column("note", sa.String(50)))


def downgrade() -> None:
    op.drop_table("mig{k:05d}")
'''


def generate(out: pathlib.Path, files: int, columns: int, revisions: int) -> None:
    models = out / "models"
    versions = out / "migrations" / "versions"
    models.mkdir(parents=True, exist_ok=True)
    versions.mkdir(parents=True, exist_ok=True)
    (out / "pyproject.toml").write_text('[project]\nname = "large-workspace-fixture"\n')
    (models / "__init__.py").write_text("")
    (models / "base.py").write_text(BASE)
    for i in range(files):
        prev_fk = prev_rel = ""
        if i > 0:
            prev_fk = (
                f'    prev_id: Mapped[int | None] = mapped_column(ForeignKey("t{i - 1:05d}.id"))\n'
            )
            prev_rel = f'    prev: Mapped[M{i - 1:05d} | None] = relationship(foreign_keys=[prev_id])\n'
            # The relationship target needs an import of the previous model.
        cols = "".join(
            f"    c{c}: Mapped[str] = mapped_column(String(50))\n" for c in range(columns)
        )
        text = MODEL.format(i=i, prev_fk=prev_fk, columns=cols, prev_rel=prev_rel)
        if i > 0:
            text = text.replace(
                "from .base import Base\n",
                f"from .base import Base\nfrom .m{i - 1:05d} import M{i - 1:05d}\n",
            )
        (models / f"m{i:05d}.py").write_text(text)
    (models / "m_broken.py").write_text(BROKEN)
    for k in range(revisions):
        down = "None" if k == 0 else f'"r{k - 1:05d}"'
        (versions / f"{k:05d}_rev.py").write_text(REVISION.format(k=k, down=down))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", required=True, type=pathlib.Path)
    parser.add_argument("--files", type=int, default=600, help="model files (one model each)")
    parser.add_argument("--columns", type=int, default=8, help="data columns per model")
    parser.add_argument("--revisions", type=int, default=200, help="Alembic chain length")
    args = parser.parse_args()
    generate(args.out, args.files, args.columns, args.revisions)


if __name__ == "__main__":
    main()
