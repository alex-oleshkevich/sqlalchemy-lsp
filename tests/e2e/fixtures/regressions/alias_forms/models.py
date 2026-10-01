"""Alias definitions written with qualified calls, PEP 695, or nested aliases."""
import typing

import sqlalchemy as sa
from sqlalchemy import orm
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

QualPk = typing.Annotated[int, orm.mapped_column(sa.Integer, primary_key=True)]
type NewPk = typing.Annotated[int, mapped_column(sa.Integer, primary_key=True)]
BasePk = typing.Annotated[int, mapped_column(sa.Integer, primary_key=True)]
WrapPk = typing.Annotated[BasePk, "documented"]


class Base(DeclarativeBase):
    pass


class C(Base):
    __tablename__ = "c"
    id: Mapped[QualPk]


class D(Base):
    __tablename__ = "d"
    id: Mapped[NewPk]


class E(Base):
    __tablename__ = "e"
    id: Mapped[WrapPk]
