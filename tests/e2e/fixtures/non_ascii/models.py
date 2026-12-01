from __future__ import annotations

from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class Author(Base):
    __tablename__ = "authors"
    id: Mapped[int] = mapped_column(primary_key=True)
    nom: Mapped[str] = mapped_column()  # 名前 😀
    livres_écrits: Mapped[list[Book]] = relationship(back_populates="écrivain")


class Book(Base):
    __tablename__ = "books"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey("authors.id"))
    écrivain: Mapped[Author] = relationship(back_populates="livres_écrits")
    clé_étrangère: Mapped[int] = mapped_column(ForeignKey("inconnue.id"))
    éditeur: Mapped[Author] = relationship(doc="名前 😀", back_populates="absent")
