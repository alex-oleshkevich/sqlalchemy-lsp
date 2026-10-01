"""PK alias imported from an installed library (not present in the workspace)."""
from aerie.columns import IntPk, UUIDPk
from sqlalchemy.orm import DeclarativeBase, Mapped


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[IntPk]
    name: Mapped[str]


class Token(Base):
    __tablename__ = "tokens"
    id: Mapped[UUIDPk]
