from __future__ import annotations

from typing import Optional

import sqlalchemy as sql
from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(sql.Integer, primary_key=True)
    prénom: Mapped[Optional[str]] = mapped_column(nullable=False)
    tags: Mapped[list] = mapped_column(sql.JSON, default=[])
    posts: Mapped[list[Post]] = relationship()


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    user_id: Mapped[int] = mapped_column(ForeignKey("users.id"), nullable=True)
