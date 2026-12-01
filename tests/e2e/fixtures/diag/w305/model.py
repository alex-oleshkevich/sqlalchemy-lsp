from __future__ import annotations

from sqlalchemy import ForeignKeyConstraint
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class Parent(Base):
    __tablename__ = "parent"
    a: Mapped[int] = mapped_column(primary_key=True)
    b: Mapped[int] = mapped_column(primary_key=True)


class Child(Base):
    __tablename__ = "child"
    id: Mapped[int] = mapped_column(primary_key=True)
    a_id: Mapped[int] = mapped_column()
    b_id: Mapped[int] = mapped_column()
    parent: Mapped[Parent] = relationship()  # composite FK, no foreign_keys= → SQLA-W305
    __table_args__ = (
        ForeignKeyConstraint(["a_id", "b_id"], ["parent.a", "parent.b"], name="fk_child_parent"),
    )
