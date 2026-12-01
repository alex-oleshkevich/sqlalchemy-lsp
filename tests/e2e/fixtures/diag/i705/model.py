from __future__ import annotations

from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    title: Mapped[str] = mapped_column()


class Badge(Base):
    __tablename__ = "badges"  # never created by a migration → SQLA-I705
    id: Mapped[int] = mapped_column(primary_key=True)
