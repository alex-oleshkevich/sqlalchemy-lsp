"""MappedAsDataclass mixed into a model with no primary key must still report W104."""
from sqlalchemy.orm import DeclarativeBase, Mapped, MappedAsDataclass


class Base(DeclarativeBase):
    pass


class Loose(MappedAsDataclass, Base):
    __tablename__ = "loose"
    a: Mapped[int]
