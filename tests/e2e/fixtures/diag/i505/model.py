from __future__ import annotations

import sqlalchemy as sql  # non-conventional alias → SQLA-I505
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(sql.Integer, primary_key=True)
