"""Alias carries primary_key; the RHS mapped_column() adds more options."""
import typing
import uuid

import sqlalchemy as sa
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

IntPk = typing.Annotated[int, mapped_column(sa.Integer, primary_key=True)]
UUIDPk = typing.Annotated[uuid.UUID, mapped_column(sa.UUID(), primary_key=True)]


class Base(DeclarativeBase):
    pass


class A(Base):
    __tablename__ = "a"
    id: Mapped[IntPk] = mapped_column(sa.Identity())


class B(Base):
    __tablename__ = "b"
    id: Mapped[UUIDPk] = mapped_column(default=uuid.uuid4)
