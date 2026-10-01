"""Imported stdlib column types are not aliases: a model with only those still has no PK."""
from datetime import datetime
from uuid import UUID

from sqlalchemy.orm import DeclarativeBase, Mapped


class Base(DeclarativeBase):
    pass


class Event(Base):
    __tablename__ = "events"
    at: Mapped[datetime]
    ref: Mapped[UUID]
