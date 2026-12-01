from sqlalchemy import Column, Integer
from sqlalchemy.orm import declarative_base

Base = declarative_base()  # legacy factory → SQLA-W502


class User(Base):
    __tablename__ = "users"
    id = Column(Integer, primary_key=True)
