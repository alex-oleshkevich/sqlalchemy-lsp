"""Primary key declared on a mixin and referenced by a foreign key."""
import typing

import sqlalchemy as sa
from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

IntPk = typing.Annotated[int, mapped_column(sa.Integer, primary_key=True)]


class Base(DeclarativeBase):
    pass


class IdMixin:
    id: Mapped[IntPk]


class Author(IdMixin, Base):
    __tablename__ = "authors"
    name: Mapped[str]


class Book(IdMixin, Base):
    __tablename__ = "books"
    author_id: Mapped[int] = mapped_column(ForeignKey("authors.id"))
